//! Scaling of decoded pixels through the system's vImage, which adds no code to the service, unlike a resizing crate
//! that compiles its filters for every pixel format and every instruction set of the processor.

use std::ffi::c_void;

#[repr(C)]
struct Buffer {
    data: *mut c_void,
    height: usize,
    width: usize,
    row_bytes: usize,
}

impl Buffer {
    fn of(image: &mut image::RgbaImage) -> Self {
        let (width, height) = (image.width() as usize, image.height() as usize);
        Buffer {
            data: image.as_mut_ptr().cast(),
            height,
            width,
            row_bytes: width * 4,
        }
    }
}

const NO_FLAGS: u32 = 0;

#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    fn vImageScale_ARGB8888(src: *const Buffer, dest: *const Buffer, temp: *mut c_void, flags: u32) -> isize;
    fn vImagePremultiplyData_RGBA8888(src: *const Buffer, dest: *const Buffer, flags: u32) -> isize;
    fn vImageUnpremultiplyData_RGBA8888(src: *const Buffer, dest: *const Buffer, flags: u32) -> isize;
}

/// `image` at `width` × `height` through vImage's Lanczos filter; with `alpha`, colours are weighted by it while
/// scaled, so that fully transparent pixels lend none of theirs to the edges beside them.
pub fn scaled(mut image: image::RgbaImage, width: u32, height: u32, alpha: bool) -> Option<image::RgbaImage> {
    let mut scaled = image::RgbaImage::new(width, height);
    let (source, target) = (Buffer::of(&mut image), Buffer::of(&mut scaled));
    // SAFETY: Both buffers describe whole images whose memory they point into and which outlive these calls; the
    // premultiplying calls may work in place, as their source and destination share data and row bytes, while the
    // scaling reads one image and writes another.
    let failed = unsafe {
        (alpha && vImagePremultiplyData_RGBA8888(&source, &source, NO_FLAGS) != 0)
            || vImageScale_ARGB8888(&source, &target, std::ptr::null_mut(), NO_FLAGS) != 0
            || (alpha && vImageUnpremultiplyData_RGBA8888(&target, &target, NO_FLAGS) != 0)
    };
    (!failed).then_some(scaled)
}
