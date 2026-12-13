import { test } from "node:test";
import assert from "node:assert/strict";
import { chooseOutput, isPaired, monitorInput, monitorProblem } from "../src/routing.js";

const standard = "CABLE Input (VB-Audio Virtual Cable)";
const multi = "CABLE In 16ch (VB-Audio Virtual Cable)";
const a = "CABLE-A Input (VB-Audio Cable A)";
const b = "CABLE-B Input (VB-Audio Cable B)";
const inputs = [b, standard, a].map(name => name.replace("Input", "Output"));

test("first launch never silently routes calls to a physical or unknown output", () => {
  for (const names of [[], ["Speakers", "Headphones"], ["VB-Audio Soundcard"], ["Microphone"], ["default"]]) {
    assert.equal(chooseOutput(names), "");
  }
  assert.equal(chooseOutput(["Speakers"], "Speakers"), "Speakers");
  assert.equal(chooseOutput(["Speakers", "BlackHole 2ch"]), "BlackHole 2ch");
  assert.equal(chooseOutput(["default", "Micro"]), "Micro");
});

test("VB-CABLE recording endpoint follows the selected cable, regardless of enumeration order", () => {
  assert.equal(chooseOutput(["Speakers", a, b, standard]), standard);
  assert.equal(chooseOutput(["Speakers", b]), b);
  assert.equal(monitorInput(standard, inputs), inputs[1]);
  assert.equal(monitorInput(a, inputs), inputs[2]);
  assert.equal(monitorInput(b, inputs), inputs[0]);
  assert.equal(monitorInput(a, inputs.slice(0, 2)), null);
});

test("the 16-channel alias shares a cable but requires explicit playback selection", () => {
  assert.equal(chooseOutput([multi, a, standard]), standard);
  assert.equal(chooseOutput([multi, a]), a);
  assert.equal(chooseOutput(["Speakers", multi]), "");
  assert.equal(chooseOutput([standard, multi], multi), multi);
  assert.equal(monitorInput(multi, inputs), inputs[1]);
  assert.equal(monitorInput(multi, ["CABLE Output (Other)", ...inputs]), inputs[1]);
  assert.equal(monitorInput("CABLE In 16ch", ["CABLE Output (1)", "CABLE Output (2)"]), null);
  assert.equal(monitorInput("CABLE In 16ch Extra", inputs), null);
  assert.equal(monitorInput("CABLE In 8ch", inputs), null);
  assert.equal(isPaired("CABLE-A In 16ch", inputs[2]), true);
  assert.equal(isPaired("CABLE-A In 16ch", inputs[0]), false);
});

test("both playback aliases conflict even in direct mode and cannot monitor their own input", () => {
  const route = { output: standard, local: multi, input: inputs[1], localOk: true, inputOk: true };
  for (const monitoring of [true, false]) {
    assert.equal(monitorProblem({ ...route, monitoring }), "monitorConflict");
    assert.equal(monitorProblem({ ...route, monitoring, local: standard, output: multi }), "monitorConflict");
    assert.equal(monitorProblem({ ...route, monitoring, output: a, input: inputs[2] }), "");
  }
  assert.equal(monitorProblem({ ...route, monitoring: true, output: b }), "monitorLoop");
});

test("explicit unplugged endpoints stay pinned; automatic selection avoids ambiguous inputs", () => {
  assert.equal(chooseOutput([standard], b), b);
  assert.equal(monitorInput(standard, [], inputs[0]), inputs[0]);
  assert.equal(monitorInput(standard, inputs, inputs[2]), inputs[2]);
  assert.equal(monitorInput("CABLE Input", ["CABLE Output (1)", "CABLE Output (2)"]), null);
  assert.equal(monitorInput("Headphones", ["Built-in mic", ...inputs]), null);
});

test("BlackHole variants and Linux Micro use the right virtual recording source", () => {
  assert.equal(monitorInput("BlackHole 2ch", ["BlackHole 16ch", "BlackHole 2ch"]), "BlackHole 2ch");
  assert.equal(monitorInput("BlackHole 16ch", ["BlackHole 2ch"]), null);
  assert.equal(monitorInput("Micro", ["Micro.monitor", "MicroMic"]), "MicroMic");
  assert.equal(monitorInput("Micro", ["Micro"]), "Micro");
});

test("local playback reports conflicts and failed devices even outside monitor mode", () => {
  const route = { output: a, local: "Headphones", input: inputs[2], monitoring: false, localOk: true, inputOk: true };
  assert.equal(monitorProblem(route), "");
  assert.equal(monitorProblem({ ...route, local: a }), "monitorConflict");
  assert.equal(monitorProblem({ ...route, localOk: false }), "monitorOutputError");
  assert.equal(monitorProblem({ ...route, inputOk: false }), "");
  assert.equal(monitorProblem({ ...route, monitoring: true, inputOk: false }), "monitorInputError");
  assert.equal(monitorProblem({ ...route, monitoring: true, input: null }), "monitorInputError");
  assert.equal(monitorProblem({ ...route, monitoring: true, local: b, input: inputs[0] }), "monitorLoop");
  assert.equal(monitorProblem({ ...route, monitoring: true, local: b }), "");
});
