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
