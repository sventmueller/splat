// The libraries load with the first formula or diagram: together they are 15 MB of script, which documents
// without formulas or diagrams never need.
const loading = {};
function load(src) {
  loading[src] ??= new Promise((resolve, reject) => {
    const script = document.createElement("script");
    script.src = src;
    script.onload = resolve;
    script.onerror = () => reject(new Error("cannot load " + src));
    document.head.appendChild(script);
  });
  return loading[src];
}

// MathJax draws text outside its fonts letter by letter, which breaks letters that join, combine or run from right to
// left; a text with a font of its own stays one piece.
const SHAPED_TEXT = /[\p{Script=Arabic}\p{Script=Hebrew}\p{Script=Nko}\p{Script=Syriac}\p{Script=Thaana}\p{M}]/u;

function keepShapedTextWhole({ data }) {
  data.root.walkTree((node) => {
    if (!node.isKind("mtext")) return;
    const text = node.childNodes.filter((child) => child.isKind("text")).map((child) => child.getText()).join("");
    if (!SHAPED_TEXT.test(text)) return;
    const variant = node.attributes.get("mathvariant");
    delete node.attributes.getAllAttributes().mathvariant;
    node.attributes.set("fontfamily", "serif");
    if (variant.includes("bold")) node.attributes.set("fontweight", "bold");
    if (variant.includes("italic")) node.attributes.set("fontstyle", "italic");
  });
}

// MathJax 4 lays out a line break outside an environment across the full width of a container this page does not have.
function ignoreLineBreaks({ data }) {
  data.root.walkTree((node) => {
    if (node.isKind("mspace")) node.attributes.set("linebreak", "auto");
  });
}

const packagesOfInput = () => MathJax.startup.input[0].parseOptions.packageData.get("require").required.length;

let packagesAtStart;
function freshInput() {
  MathJax.startup.getComponents();
  const { postFilters } = MathJax.startup.input[0];
  postFilters.add(keepShapedTextWhole);
  postFilters.add(ignoreLineBreaks);
  packagesAtStart = packagesOfInput();
}

let mathLoaded;
let mathStyle;
function loadMath() {
  mathLoaded ??= load("js/mathjax/tex-mml-svg-mathjax-tex.js")
    .then(() => MathJax.startup.promise)
    .then(() => {
      freshInput();
      // MathJax's stylesheet draws tables and errors; a formula leaves it behind with this page, and the SVG library would
      // then fill their shapes black.
      mathStyle = MathJax.svgStylesheet().textContent.match(/g\[data-mml-node="(?:merror|mtable)"\][^{]*\{[^}]*\}/g).join("");
    });
  return mathLoaded;
}

// Each formula is one picture that any document may show again, so none may depend on what rendered before it: MathJax
// keeps labels, numbers, definitions and what `\\require` loaded for the life of the page, and only a new input forgets the
// last of them. `macros` are the definitions of the formula's document; one that fails must not take the formula along.
async function startFormula(macros) {
  if (packagesOfInput() !== packagesAtStart) freshInput();
  MathJax.tex2mml("\\begingroupSandbox");
  if (macros) await MathJax.tex2mmlPromise(macros).catch(() => {});
  // `MathJax.texReset` keeps resetting the input it was made with.
  MathJax.startup.input[0].reset();
}

async function renderMath(tex, display, color, macros) {
  await loadMath();
  await startFormula(macros);
  const node = await MathJax.tex2svgPromise(tex, { display });
  const svg = node.querySelector("svg");
  const style = svg.getAttribute("style") || "";
  // A formula with a \\tag stretches across a container this page does not have; its least width is what it takes.
  const width = svg.getAttribute("width");
  const w = parseFloat(width.endsWith("%") ? style.match(/min-width:\s*([\d.]+)ex/)?.[1] : width);
  const h = parseFloat(svg.getAttribute("height"));
  const match = style.match(/vertical-align:\s*(-?[\d.]+)ex/);
  const va = match ? parseFloat(match[1]) : 0;
  const error = node.querySelector("[data-mjx-error]");
  svg.setAttribute("width", w * 16);
  svg.setAttribute("height", h * 16);
  svg.setAttribute("color", color);
  svg.removeAttribute("style");
  const rules = document.createElementNS(svg.namespaceURI, "style");
  rules.textContent = mathStyle;
  svg.prepend(rules);
  return { svg: svg.outerHTML, w, h, va, error: error ? error.getAttribute("data-mjx-error") : "" };
}

let counter = 0;
async function renderMermaid(code, dark) {
  const { default: mermaid } = await import("./mermaid/mermaid-max.esm.min.mjs");
  mermaid.initialize({
    startOnLoad: false,
    securityLevel: "strict",
    // The looks of `default` and `dark` before Mermaid 13.
    theme: dark ? "classic-dark" : "classic",
    htmlLabels: true,
    fontFamily: "-apple-system, 'Helvetica Neue', sans-serif",
  });
  const out = document.getElementById("out");
  out.innerHTML = "";
  let picture;
  try {
    picture = await mermaid.render("splat" + ++counter, code);
  } catch (e) {
    return { error: String(e && e.message ? e.message : e) };
  }
  out.innerHTML = picture.svg;
  // The SVG text holds only placeholders for labels in HTML; this puts the labels in.
  picture.bindFunctions?.(out);
  const el = out.querySelector("svg");
  const box = el.viewBox.baseVal;
  el.style.maxWidth = "none";
  el.setAttribute("width", box.width);
  el.setAttribute("height", box.height);
  const r = el.getBoundingClientRect();
  return { x: r.x, y: r.y, w: r.width, h: r.height };
}

async function renderDiagram(language, code, dark) {
  if (language === "graphviz") return renderGraphviz(code, dark);
  if (language === "plantuml") return renderPlantUml(code, dark);
  return renderMermaid(code, dark);
}

// Shows an SVG at the size its view box gives and reports where it stands, for the PDF of that rectangle.
function place(svgText) {
  const out = document.getElementById("out");
  out.innerHTML = svgText;
  const el = out.querySelector("svg");
  if (!el) return { error: "no picture" };
  const box = el.viewBox && el.viewBox.baseVal;
  if (box && box.width > 0 && box.height > 0) {
    el.setAttribute("width", box.width);
    el.setAttribute("height", box.height);
  }
  el.style.maxWidth = "none";
  el.style.width = "";
  el.style.height = "";
  const r = el.getBoundingClientRect();
  return { x: r.x, y: r.y, w: r.width, h: r.height };
}

// Where the graph opens: a brace in a comment or a quoted name before it would take the defaults along.
function graphBrace(code) {
  let i = 0;
  while (i < code.length) {
    const c = code[i];
    if (c === "{") return i;
    if (c === '"') {
      for (i++; i < code.length && code[i] !== '"'; i += code[i] === "\\" ? 2 : 1);
      i++;
    } else if (code.startsWith("/*", i)) {
      const end = code.indexOf("*/", i + 2);
      if (end < 0) return -1;
      i = end + 2;
    } else if (code.startsWith("//", i) || (c === "#" && (i === 0 || code[i - 1] === "\n"))) {
      i = code.indexOf("\n", i);
      if (i < 0) return -1;
    } else {
      i++;
    }
  }
  return -1;
}

async function renderGraphviz(code, dark) {
  await load("js/viz-global.js");
  const viz = await Viz.instance();
  const c = dark ? "#e8e8ed" : "#1d1d1f";
  const font = `fontname="Helvetica", fontcolor="${c}", color="${c}"`;
  // Defaults at the top of the graph; what the graph sets itself later wins.
  const defaults = `graph [${font}, bgcolor="transparent"]; node [${font}]; edge [${font}]; `;
  const at = graphBrace(code);
  const source = at < 0 ? code : code.slice(0, at + 1) + defaults + code.slice(at + 1);
  try {
    return place(viz.renderString(source, { format: "svg" }));
  } catch (e) {
    document.getElementById("out").innerHTML = "";
    return { error: String(e && e.message ? e.message : e) };
  }
}

async function renderPlantUml(code, dark) {
  await load("js/viz-global.js");
  // PlantUML would fetch its themes on demand, which the policy of this page blocks.
  await load("js/themes.js");
  await load("js/plantuml.js");
  let lines = code.replace(/\n$/, "").split("\n");
  if (!lines.some((l) => l.trim().startsWith("@start"))) lines = ["@startuml", ...lines, "@enduml"];
  let svg;
  try {
    svg = await new Promise((resolve, reject) => PlantUML.renderToString(lines, resolve, reject, { dark }));
  } catch (e) {
    document.getElementById("out").innerHTML = "";
    return { error: String(e && e.message ? e.message : e) };
  }
  return place(svg);
}
