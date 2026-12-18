// From the repository root, install the evaluator once and run the fixtures offline.
// npm install --prefix target/renovate-check --no-save --no-package-lock --ignore-scripts jsonata@2
// NODE_PATH=./target/renovate-check/node_modules node --test renovate/preset.test.cjs
const assert = require("node:assert/strict")
const test = require("node:test")
const jsonata = require("jsonata")
const extract = jsonata(require("./default.json").customManagers[0].matchStrings[0])

test("track exact versions and the BOM import, leaving version references alone", async () => {
  const entries = await extract.evaluate({
    boms: { "g:platform": "1.2.0" },
    dependencies: {
      "g:managed": "bom",
      "g:detailed": { version: "bom" },
      "g:default": "catalog",
      "g:named": "catalog:stable",
      "g:direct": "1.2.3",
      "g:pin": { version: "1.0.0" },
    },
  })
  assert.deepEqual(entries.map(e => [e.depName, e.currentValue]).sort(), [
    ["g:direct", "1.2.3"],
    ["g:pin", "1.0.0"],
    ["g:platform", "1.2.0"],
  ])
})

test("track literal bundle pins and catalog owners without treating references as versions", async () => {
  const entries = await extract.evaluate({
    toolchain: { scala: "3.9.0" },
    catalog: { "g:default": "1.1.0", "g:list": "1.2.0" },
    catalogs: { stable: { "g:named": "1.3.0" } },
    bundles: {
      mixed: {
        "g:managed": "bom",
        "g:default": "catalog",
        "g:named": "catalog:stable",
        "g:literal": "1.4.0",
        "g::cross": "1.5.0",
      },
      shorthand: ["g:list"],
    },
    dependencies: { bundles: ["mixed", "shorthand"] },
  })
  assert.deepEqual(entries.map(e => [e.packageName, e.currentValue]).sort(), [
    ["g:cross_3", "1.5.0"],
    ["g:default", "1.1.0"],
    ["g:list", "1.2.0"],
    ["g:literal", "1.4.0"],
    ["g:named", "1.3.0"],
  ])
})

test("keep a single literal after JSONata collapses a singleton sequence", async () => {
  const entries = await extract.evaluate({
    bundles: { utilities: { "g:only": "1.2.3", "g:managed": "bom" } },
  })
  assert.deepEqual(entries.map(e => [e.depName, e.currentValue]), [["g:only", "1.2.3"]])
})
