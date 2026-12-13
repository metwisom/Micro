// CPAL exposes the device name to the UI. Keep the letter on each VB-CABLE pair:
// CABLE-A Input and CABLE-B Output belong to different virtual devices.
function cable(name, direction) {
  const match = name?.match(/\bcable(?:[- ]([a-z]))?\s+(input|output)\b/i);
  if (!match || match[2].toLowerCase() !== direction) return null;
  return match[1]?.toLowerCase() ?? "";
}

function normalized(name) {
  return name?.trim().toLowerCase() ?? "";
}

// VB-CABLE exposes two playback endpoints for one cable. Recognise the alias
// for pairing and loop prevention only, never for first-launch selection.
function playbackName(name) {
  return normalized(name).replace(/^(cable(?:[- ][a-z])?)\s+in\s+16ch(?=\s*(?:\(|$))/, "$1 input");
}

export function chooseOutput(outputs, selected) {
  // An unplugged explicit device must remain selected until it returns.
  return selected || outputs.find(name => cable(name, "input") === "")
    || outputs.find(name => cable(name, "input") !== null)
    || outputs.find(name => /^(?:blackhole(?:\s+\d+ch)?|micro)$/i.test(name.trim()))
    || "";
}

export function isPaired(output, input) {
  if (!output || !input) return false;
  const letter = cable(playbackName(output), "input");
  if (letter !== null) return letter === cable(input, "output");
  if (normalized(output) === "micro") return /^(micro|micromic|micro\.monitor)$/i.test(input.trim());
  return /blackhole/i.test(output) && normalized(output) === normalized(input);
}

export function monitorInput(output, inputs, selected) {
  if (selected) return selected;
  const matches = inputs.filter(name => isPaired(output, name));
  if (matches.length === 1) return matches[0];
  if (normalized(output) === "micro") {
    return matches.find(name => normalized(name) === "micromic") ?? null;
  }
  // With two versions of the same cable, prefer an exact driver-name match.
  const expected = playbackName(output).replace(/\binput\b/, "output");
  return matches.find(name => normalized(name) === expected) ?? null;
}

export function monitorProblem({ output, local, input, monitoring, localOk, inputOk }) {
  const letter = cable(playbackName(output), "input");
  const sameCable = letter !== null && letter === cable(playbackName(local), "input");
  if (sameCable || (local && normalized(output) === normalized(local))) return "monitorConflict";
  if (!localOk) return "monitorOutputError";
  if (monitoring && isPaired(local, input)) return "monitorLoop";
  if (monitoring && (!input || !inputOk)) return "monitorInputError";
  return "";
}
