// SPDX-License-Identifier: MPL-2.0
// External-reader verification script for Wathaeq CI.
// Checks PDFs saved by Wathaeq with TWO independent free PDF readers:
//   1. Poppler (pdfinfo, pdftotext, pdftoppm) — external CLI verifier in CI only.
//   2. pdfjs-dist (Mozilla pdf.js, Apache-2.0) — verifies annotations, contents,
//      form fields, and visual signatures parse cleanly without errors.

import { execFileSync } from "node:child_process";
import { readFileSync, statSync } from "node:fs";
import { pathToFileURL } from "node:url";

const pdfjsEntry = process.env.PDFJS_MJS
  ? pathToFileURL(process.env.PDFJS_MJS).href
  : "pdfjs-dist/legacy/build/pdf.mjs";
const { getDocument } = await import(pdfjsEntry);

const args = process.argv.slice(2);
if (args.length < 1) {
  console.error("Usage: node scripts/verify_external_readers.mjs <pdf-path> [--expect-annots N] [--expect-substring TEXT] [--expect-field NAME=VAL]");
  process.exit(2);
}

const pdfPath = args[0];
let expectAnnots = 0;
const expectSubstrings = [];
const expectFields = [];

for (let i = 1; i < args.length; i++) {
  if (args[i] === "--expect-annots" && i + 1 < args.length) {
    expectAnnots = Number.parseInt(args[++i], 10);
  } else if (args[i] === "--expect-substring" && i + 1 < args.length) {
    expectSubstrings.push(args[++i]);
  } else if (args[i] === "--expect-field" && i + 1 < args.length) {
    expectFields.push(args[++i]);
  }
}

function assert(cond, msg) {
  if (!cond) {
    console.error(`FAIL: ${msg}`);
    process.exit(1);
  }
}

// 1. Reader #1: Poppler (pdfinfo, pdftotext, pdftoppm)
const pdfinfo = execFileSync("pdfinfo", [pdfPath], { encoding: "utf8" });
assert(/Pages:\s+[1-9]\d*/.test(pdfinfo), `Poppler pdfinfo reported invalid page count:\n${pdfinfo}`);
const pdftotext = execFileSync("pdftotext", [pdfPath, "-"], { encoding: "utf8" });
const ppmPrefix = `${pdfPath}.poppler`;
execFileSync("pdftoppm", ["-png", "-r", "96", "-f", "1", "-l", "1", pdfPath, ppmPrefix]);
const renderedPng = `${ppmPrefix}-1.png`;
assert(statSync(renderedPng).size > 500, `Poppler pdftoppm produced empty PNG: ${renderedPng}`);
console.log(`OK [Poppler]: pdfinfo + pdftotext (${pdftotext.length} chars) + pdftoppm rendered ${renderedPng}`);

// 2. Reader #2: Mozilla pdf.js (pdfjs-dist)
const data = new Uint8Array(readFileSync(pdfPath));
const loadingTask = getDocument({ data, useSystemFonts: true, disableFontFace: true });
const pdfDoc = await loadingTask.promise;
assert(pdfDoc.numPages >= 1, `pdf.js reported ${pdfDoc.numPages} pages`);

let totalAnnots = 0;
const allAnnotStrings = [];
const fieldValues = new Map();

for (let p = 1; p <= pdfDoc.numPages; p++) {
  const page = await pdfDoc.getPage(p);
  const annots = await page.getAnnotations();
  totalAnnots += annots.length;
  for (const a of annots) {
    if (a.contentsObj?.str) allAnnotStrings.push(a.contentsObj.str);
    if (typeof a.contents === "string" && a.contents) allAnnotStrings.push(a.contents);
    if (a.titleObj?.str) allAnnotStrings.push(a.titleObj.str);
    if (a.subject) allAnnotStrings.push(a.subject);
    if (a.fieldName) {
      fieldValues.set(a.fieldName, a.fieldValue ?? a.checkBox ?? "");
    }
  }
}

console.log(`OK [pdf.js]: ${pdfDoc.numPages} page(s), ${totalAnnots} annotation(s)`);
assert(
  totalAnnots >= expectAnnots,
  `pdf.js found ${totalAnnots} annotation(s), expected at least ${expectAnnots}`,
);

const haystack = `${pdftotext}\n${allAnnotStrings.join("\n")}`;
for (const sub of expectSubstrings) {
  assert(
    haystack.includes(sub),
    `Expected text/comment '${sub}' not found in Poppler/pdf.js output.\nAnnot strings: ${JSON.stringify(allAnnotStrings)}`,
  );
}

for (const spec of expectFields) {
  const eq = spec.indexOf("=");
  assert(eq > 0, `Invalid --expect-field spec: ${spec}`);
  const name = spec.slice(0, eq);
  const expectedVal = spec.slice(eq + 1);
  assert(fieldValues.has(name), `pdf.js did not find form field '${name}'`);
  assert(
    String(fieldValues.get(name)).includes(expectedVal),
    `pdf.js form field '${name}' was '${fieldValues.get(name)}', expected '${expectedVal}'`,
  );
}

await pdfDoc.destroy();
console.log("PASS: verified by both Poppler and pdf.js");
