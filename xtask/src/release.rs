//! The disk image, its notarization and the update feed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::*;

/// Created once with `xcrun notarytool store-credentials notary --apple-id <Apple ID> --team-id <team ID>`.
pub(crate) const NOTARY_PROFILE: &str = "notary";

/// What the release being built brings, written by hand before `cargo xtask dmg`.
const NOTES: &str = "RELEASE_NOTES.md";

const REPORT_LINE: &str =
    "Something wrong or missing? [Report it on GitHub](https://github.com/sventmueller/splat/issues/new/choose).";

/// Builds the release app signed with the Developer ID, has Apple notarize it, packs it into a disk image with a
/// link to /Applications and has Apple notarize the image too, so that Gatekeeper opens both on other Macs, each with
/// its ticket stapled. Only an image that passed all of this becomes `dist/Splat-<version>.dmg`, the copy that goes
/// into the repository: it replaces older ones there and `dist/appcast.xml` offers it to installed copies with the
/// notes of `RELEASE_NOTES.md`. The version is raised in Cargo.toml for the build, see `release_version`, and
/// committed with `dist/` as "Release Splat <version>"; a run that fails or is interrupted before the image reaches
/// `dist/` sets it back. The package for the Mac App Store is built first, with the same version.
pub(crate) fn dmg() -> Result<PathBuf, String> {
    catch_interrupts();
    let dist = root().join("dist");
    let feed_path = dist.join("appcast.xml");
    let previous_feed = fs::read_to_string(&feed_path).ok();
    let version = release_version(&version()?, previous_feed.as_deref().and_then(published_version))?;
    let notes_path = root().join(NOTES);
    let written = fs::read_to_string(&notes_path).map_err(|e| format!("{}: {e}", notes_path.display()))?;
    let notes = release_notes(&written, previous_feed.as_deref())?;
    require_store_notes(&version)?;
    require_committed(&[VERSIONED[0], VERSIONED[1], "dist"])?;
    let found = deviations(&root())?;
    if !found.is_empty() {
        return Err(format!("versions disagree:\n{}", found.join("\n")));
    }
    let raised = Raised::to(&version)?;
    let (image, tools) = notarized_image(&version)?;
    let file = format!("{APP}-{version}.dmg");
    let published = dist.join(&file);
    let signature = stdout(Command::new(tools.join("sign_update")).arg(&image))?;
    let date = stdout(
        Command::new("date")
            .env("LC_ALL", "C")
            .args(["-u", "+%a, %d %b %Y %H:%M:%S +0000"]),
    )?;
    files::create_dir_all(&dist)?;
    // From here on `dist/` holds the new version, and Cargo.toml has to name it too.
    raised.keep();
    // Copied rather than renamed: target/ may be a link to another volume.
    fs::copy(&image, &published).map_err(|e| format!("{}: {e}", published.display()))?;
    files::remove_file(&image)?;
    // GitHub's raw server caches the feed for up to five minutes, so the image the old feed offers stays one release.
    let offered = previous_feed.as_deref().and_then(offered_image).map(str::to_string);
    let feed = appcast(&version, &file, signature.trim(), date.trim(), &notes)?;
    files::write(&feed_path, feed)?;
    for entry in files::read_dir(&dist)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name != file && Some(&name) != offered.as_ref() && image_name_len(&name) == Some(name.len()) {
            run(Command::new("trash").arg(entry.path()))?;
        }
    }
    commit_release(&version)?;
    Ok(published)
}

/// The disk image of `version`, notarized and checked by Gatekeeper, in `target/`, and Sparkle's tools.
fn notarized_image(version: &str) -> Result<(PathBuf, PathBuf), String> {
    let (identity, name) = developer_id()?;
    // Checks the saved login before the release build, which takes minutes.
    run(Command::new("xcrun")
        .args(["notarytool", "history", "--keychain-profile", NOTARY_PROFILE])
        .stdout(std::process::Stdio::null()))
    .map_err(|e| {
        format!(
            "{e}\nno usable notarization login in the keychain profile \"{NOTARY_PROFILE}\"; create it with \
             `xcrun notarytool store-credentials {NOTARY_PROFILE} --apple-id <Apple ID> --team-id <team ID>`"
        )
    })?;
    let tools = sparkle()?.join("bin");
    let generate_keys = tools.join("generate_keys");
    let key = stdout(Command::new(&generate_keys).arg("-p")).map_err(|e| {
        format!(
            "{e}\nno update signing key in the keychain; import its backup with `{} -f <file>`",
            generate_keys.display()
        )
    })?;
    if key.trim() != UPDATE_KEY {
        return Err(format!(
            "the keychain's update signing key {} is not UPDATE_KEY {UPDATE_KEY}",
            key.trim()
        ));
    }
    // Ahead of the notary rounds, so that a missing store certificate or profile stops the release before they start.
    println!("{}", app_store_of(version)?.display());
    let app = assemble(Build::Distribution, version)?;
    check_no_coverage(&app)?;
    check_universal(&app)?;
    println!("signing {version} with {name}");
    sign(&app, &identity, true, Build::Distribution)?;
    run(Command::new("codesign").args(["--verify", "--strict"]).arg(&app))?;
    // The image's ticket reaches Gatekeeper only when the image is opened in the Finder; a copy taken out otherwise,
    // as Homebrew installs it, would need a network connection on first launch.
    let archive = app.with_extension("zip");
    run(Command::new("ditto")
        .args(["-c", "-k", "--keepParent"])
        .arg(&app)
        .arg(&archive))?;
    notarize(&archive)?;
    files::remove_file(&archive)?;
    run(Command::new("xcrun").args(["stapler", "staple"]).arg(&app))?;
    let image = disk_image(&app)?;
    run(Command::new("codesign")
        .args(["--force", "--sign", &identity, "--timestamp"])
        .arg(&image))?;
    notarize(&image)?;
    run(Command::new("xcrun").args(["stapler", "staple"]).arg(&image))?;
    run(Command::new("spctl")
        .args([
            "--assess",
            "--type",
            "open",
            "--context",
            "context:primary-signature",
            "--verbose",
        ])
        .arg(&image))?;
    Ok((image, tools))
}

/// What the update dialog shows: the notes written for this release and the way to report a problem.
pub(crate) fn release_notes(written: &str, previous_feed: Option<&str>) -> Result<String, String> {
    let written = written.trim();
    if written.is_empty() {
        return Err(format!("{NOTES} is empty; write what this release brings"));
    }
    if written.contains("]]>") {
        return Err(format!("{NOTES} contains ]]>, which would end the feed's text early"));
    }
    if previous_feed.is_some_and(|feed| feed.contains(written)) {
        return Err(format!("{NOTES} still holds the notes of the previous release"));
    }
    Ok(format!("{written}\n\n{REPORT_LINE}"))
}

/// The update feed Sparkle reads: the newest disk image with the EdDSA signature and length `sign_update` printed for
/// it. Older Macs than `MINIMUM_SYSTEM` are not offered it.
pub(crate) fn appcast(version: &str, image: &str, signature: &str, date: &str, notes: &str) -> Result<String, String> {
    if !signature.starts_with("sparkle:edSignature=\"") || !signature.contains(" length=\"") {
        return Err(format!("sign_update printed {signature:?}"));
    }
    Ok(format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle">
  <channel>
    <title>{APP}</title>
    <item>
      <title>{APP} {version}</title>
      <pubDate>{date}</pubDate>
      <sparkle:version>{version}</sparkle:version>
      <sparkle:shortVersionString>{version}</sparkle:shortVersionString>
      <sparkle:minimumSystemVersion>{MINIMUM_SYSTEM}</sparkle:minimumSystemVersion>
      <description sparkle:format="markdown"><![CDATA[{notes}]]></description>
      <enclosure url="{DOWNLOADS}/{image}" {signature} type="application/octet-stream"/>
    </item>
  </channel>
</rss>
"#
    ))
}

/// The name of the disk image an update feed offers.
pub(crate) fn offered_image(appcast: &str) -> Option<&str> {
    let url = appcast.split("<enclosure url=\"").nth(1)?.split('"').next()?;
    url.strip_prefix(DOWNLOADS)?.strip_prefix('/')
}

/// Length of the disk image name `Splat.dmg` or `Splat-<version>.dmg` at the start of `s`.
pub(crate) fn image_name_len(s: &str) -> Option<usize> {
    let rest = s.strip_prefix(APP)?;
    if rest.starts_with(".dmg") {
        return Some(APP.len() + 4);
    }
    let rest = rest.strip_prefix('-')?;
    let end = rest.find(".dmg")?;
    is_version(&rest[..end]).then_some(APP.len() + 1 + end + 4)
}

/// A coverage build, as a manual `cargo llvm-cov` run can leave, would write measurement files on users' Macs.
pub(crate) fn check_no_coverage(app: &Path) -> Result<(), String> {
    let load_commands = stdout(
        Command::new("otool")
            .args(["-arch", "all", "-l"])
            .arg(app.join("Contents/MacOS").join(APP)),
    )?;
    if load_commands.contains("__llvm_prf") {
        return Err("the release binary carries coverage counters; run `cargo clean` and try again".into());
    }
    Ok(())
}

/// SHA-1 hash and name of the first valid Developer ID Application identity in the keychains.
pub(crate) fn developer_id() -> Result<(String, String), String> {
    identity("codesigning", &["Developer ID Application:"])
}

/// SHA-1 hash and name of the first valid identity whose name starts with one of `kinds`, among those `security` lists
/// for `policy`: installer certificates are no code signing identities.
pub(crate) fn identity(policy: &str, kinds: &[&str]) -> Result<(String, String), String> {
    let listed = stdout(Command::new("security").args(["find-identity", "-v", "-p", policy]))?;
    listed
        .lines()
        .find_map(|line| {
            let name = line.split('"').nth(1)?;
            let hash = line.split_whitespace().nth(1)?;
            kinds
                .iter()
                .any(|kind| name.starts_with(kind))
                .then(|| (hash.to_string(), name.to_string()))
        })
        .ok_or_else(|| format!("no {} certificate in the keychain", kinds.join(" or ")))
}

/// Packs the app with a link to /Applications into a compressed, read-only disk image.
pub(crate) fn disk_image(app: &Path) -> Result<PathBuf, String> {
    let out = app.parent().ok_or("the app has no parent directory")?;
    let staging = out.join("dmg-staging");
    let writable = out.join(format!("{APP}-writable.dmg"));
    let image = out.join(format!("{APP}.dmg"));
    for file in [&writable, &image] {
        if file.exists() {
            files::remove_file(file)?;
        }
    }
    if staging.exists() {
        files::remove_dir_all(&staging)?;
    }
    files::create_dir_all(&staging)?;
    run(Command::new("ditto").arg(app).arg(staging.join(format!("{APP}.app"))))?;
    std::os::unix::fs::symlink("/Applications", staging.join("Applications"))
        .map_err(|e| format!("{}: {e}", staging.display()))?;
    run(Command::new("hdiutil")
        .args(["create", "-volname", APP, "-format", "UDRW", "-ov", "-srcfolder"])
        .arg(&staging)
        .arg(&writable)
        .stdout(std::process::Stdio::null()))?;
    let attached = stdout(
        Command::new("hdiutil")
            .args(["attach", "-readwrite", "-noverify", "-noautoopen"])
            .arg(&writable),
    )?;
    let mount = attached
        .lines()
        .find_map(|l| l.split('\t').map(str::trim).find(|f| f.starts_with("/Volumes/")))
        .map(PathBuf::from)
        .ok_or("hdiutil attach reported no mount point")?;
    let laid_out = lay_out(&mount);
    let detached = run(Command::new("hdiutil")
        .arg("detach")
        .arg(&mount)
        .stdout(std::process::Stdio::null()));
    if detached.is_err() {
        run(Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(&mount)
            .stdout(std::process::Stdio::null()))?;
    }
    laid_out.map_err(|e| format!("laying out the disk image window: {e}"))?;
    run(Command::new("hdiutil")
        .args(["convert", "-format", "ULMO", "-o"])
        .arg(&image)
        .arg(&writable)
        .stdout(std::process::Stdio::null()))?;
    files::remove_file(&writable)?;
    files::remove_dir_all(&staging)?;
    Ok(image)
}

/// The centres of the two icons in points from the top left of the window's content, either side of the arrow in
/// the background.
const APP_ICON_AT: (u32, u32) = (120, 150);
const APPLICATIONS_ICON_AT: (u32, u32) = (380, 150);

/// Finder keeps window size, icon positions and background in the image's .DS_Store, so only Finder itself can
/// write them, on the mounted image. Needs the Automation permission for Finder.
///
/// `assets/dmg-background.tiff` holds `assets/dmg-background.svg` rendered by resvg at 500 × 300 and 1000 × 600
/// pixels, joined with `tiffutil -cathidpicheck`; with a single 500 × 300 image, Retina screens show it blurred.
pub(crate) fn lay_out(mount: &Path) -> Result<(), String> {
    let background = root().join("assets").join("dmg-background.tiff");
    files::create_dir_all(mount.join(".background"))?;
    fs::copy(&background, mount.join(".background/background.tiff"))
        .map_err(|e| format!("{}: {e}", background.display()))?;
    let disk = mount
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("mount point without a name")?;
    let script = format!(
        r#"tell application "Finder"
  tell disk "{disk}"
    open
    set current view of container window to icon view
    set toolbar visible of container window to false
    set statusbar visible of container window to false
    set bounds of container window to {{400, 200, 900, 500}}
    set viewOptions to the icon view options of container window
    set arrangement of viewOptions to not arranged
    set icon size of viewOptions to 96
    set background picture of viewOptions to file ".background:background.tiff"
    set position of item "{APP}.app" of container window to {{{app_x}, {app_y}}}
    set position of item "Applications" of container window to {{{applications_x}, {applications_y}}}
    close
    open
    update without registering applications
    delay 1
    close
  end tell
end tell"#,
        app_x = APP_ICON_AT.0,
        app_y = APP_ICON_AT.1,
        applications_x = APPLICATIONS_ICON_AT.0,
        applications_y = APPLICATIONS_ICON_AT.1,
    );
    run(Command::new("osascript").args(["-e", &script]))?;
    // Finder saves the .DS_Store in the background once the window has closed.
    let store = mount.join(".DS_Store");
    let mut checked = Err(format!("Finder wrote no {}", store.display()));
    for _ in 0..20 {
        if let Ok(bytes) = fs::read(&store) {
            checked = check_layout(&bytes);
            if checked.is_ok() {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    checked
}

/// Checks the layout Finder stored, which is what every Mac opening the image shows.
fn check_layout(store: &[u8]) -> Result<(), String> {
    for hidden in [".background", ".fseventsd"] {
        if icon_position(store, hidden).is_some() {
            return Err(format!(
                "Finder placed the hidden {hidden} in the window, which it does only while it shows hidden files; \
                 hide them with ⇧⌘. in a Finder window and build again"
            ));
        }
    }
    for (name, expected) in [
        (format!("{APP}.app"), APP_ICON_AT),
        ("Applications".to_owned(), APPLICATIONS_ICON_AT),
    ] {
        let found = icon_position(store, &name);
        if found != Some(expected) {
            return Err(format!("Finder placed {name} at {found:?} instead of {expected:?}"));
        }
    }
    Ok(())
}

/// An icon's place in a .DS_Store: an `Iloc` record after the file name in UTF-16, holding a 16-byte `blob` that
/// starts with x and y as big-endian integers.
fn icon_position(store: &[u8], name: &str) -> Option<(u32, u32)> {
    let mut key: Vec<u8> = name.encode_utf16().flat_map(u16::to_be_bytes).collect();
    key.extend_from_slice(b"Ilocblob");
    let start = store.windows(key.len()).position(|window| window == key)? + key.len() + 4;
    let coordinate = |at: usize| {
        let bytes = store.get(at..at + 4)?;
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    };
    Some((coordinate(start)?, coordinate(start + 4)?))
}

/// Uploads a disk image or zip archive to Apple's notary service and waits for the verdict.
pub(crate) fn notarize(file: &Path) -> Result<(), String> {
    println!("waiting for Apple's notary service, usually a few minutes");
    let mut submit = Command::new("xcrun");
    submit
        .args([
            "notarytool",
            "submit",
            "--keychain-profile",
            NOTARY_PROFILE,
            "--wait",
            "--output-format",
            "json",
        ])
        .arg(file)
        .stderr(std::process::Stdio::inherit());
    let out = submit.output().map_err(|e| format!("{submit:?}: {e}"))?;
    let result = String::from_utf8_lossy(&out.stdout);
    let status = json_string(&result, "status");
    if status == Some("Accepted") && out.status.success() {
        return Ok(());
    }
    if let Some(id) = json_string(&result, "id") {
        let _ = run(Command::new("xcrun").args(["notarytool", "log", id, "--keychain-profile", NOTARY_PROFILE]));
    }
    Err(format!(
        "notarization failed: status {}, notarytool {}",
        status.unwrap_or("unknown"),
        out.status
    ))
}

/// The value of a top-level string field in notarytool's flat JSON output.
pub(crate) fn json_string<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let rest = &json[json.find(&format!("\"{key}\""))? + key.len() + 2..];
    let rest = rest.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    rest.split('"').next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(name: &str, (x, y): (u32, u32)) -> Vec<u8> {
        let mut record = u32::try_from(name.encode_utf16().count())
            .unwrap()
            .to_be_bytes()
            .to_vec();
        record.extend(name.encode_utf16().flat_map(u16::to_be_bytes));
        record.extend_from_slice(b"Ilocblob");
        record.extend_from_slice(&16u32.to_be_bytes());
        record.extend_from_slice(&x.to_be_bytes());
        record.extend_from_slice(&y.to_be_bytes());
        record.extend_from_slice(&[0xff; 8]);
        record
    }

    #[test]
    fn the_stored_layout_must_match_the_background() {
        let app = format!("{APP}.app");
        let intended = [placed(&app, APP_ICON_AT), placed("Applications", APPLICATIONS_ICON_AT)].concat();
        assert_eq!(icon_position(&intended, &app), Some(APP_ICON_AT));
        assert_eq!(icon_position(&intended, APP), None);
        assert!(check_layout(&intended).is_ok());

        // Lowspeak 1.0.0 went out like this, its icon labels below the visible area.
        let shown_hidden = [
            placed(".background", (95, 64)),
            placed(".fseventsd", (265, 64)),
            placed("Applications", (380, 177)),
            placed(&app, (120, 177)),
        ]
        .concat();
        let error = check_layout(&shown_hidden).unwrap_err();
        assert!(error.contains("hidden .background"), "{error}");
        let moved = [placed(&app, (120, 177)), placed("Applications", APPLICATIONS_ICON_AT)].concat();
        assert!(check_layout(&moved).is_err());
        assert!(check_layout(&placed("Applications", APPLICATIONS_ICON_AT)).is_err());
    }

    #[test]
    fn a_disk_image_is_named_with_or_without_a_version() {
        assert_eq!(image_name_len("Splat-1.0.3.dmg"), Some(15));
        assert_eq!(image_name_len("Splat.dmg"), Some(9));
        assert_eq!(image_name_len("Splat-notes.dmg"), None);
    }

    #[test]
    fn every_readme_downloads_the_fixed_name_in_the_latest_release() {
        let languages = files::read_dir(root().join("resources"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "lproj"))
            .count();
        let mut readmes = vec![root().join("README.md")];
        readmes.extend(
            files::read_dir(root().join("assets/readme"))
                .unwrap()
                .flatten()
                .map(|entry| entry.path().join("README.md"))
                .filter(|readme| readme.is_file()),
        );
        assert_eq!(readmes.len(), languages);
        for readme in readmes {
            let text = fs::read_to_string(&readme).unwrap();
            assert!(
                text.contains("https://github.com/sventmueller/splat/releases/latest/download/Splat.dmg"),
                "{}",
                readme.display()
            );
            assert!(
                !text.contains("/main/dist/Splat") && !text.contains("Splat-1."),
                "{}",
                readme.display()
            );
        }
    }

    #[test]
    fn the_feed_carries_the_notes_of_this_release_and_the_way_to_report_a_problem() {
        let notes = release_notes("- New.\n", None).unwrap();
        assert_eq!(notes, format!("- New.\n\n{REPORT_LINE}"));
        let feed = appcast(
            "1.0.4",
            "Splat-1.0.4.dmg",
            "sparkle:edSignature=\"c2ln\" length=\"42\"",
            "",
            &notes,
        )
        .unwrap();
        assert!(feed.contains("<description sparkle:format=\"markdown\"><![CDATA[- New.\n\nSomething wrong"));
        assert!(release_notes(" \n", None).is_err());
        assert!(release_notes("a ]]> b", None).is_err());
        assert!(release_notes("- New.\n", Some(&feed)).is_err());
        assert!(release_notes("- Newer.\n", Some(&feed)).is_ok());
    }
}
