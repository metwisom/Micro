// Read the release graph from stdin. Only public package coordinates may
// leave this process. Never send the raw report, paths or project identity.
import { readFileSync } from "node:fs";

function rust(report, add) {
  const lock = readFileSync(new URL("../tauri/src-tauri/Cargo.lock", import.meta.url), "utf8");
  const crates = new Set();
  for (const entry of lock.split("[[package]]").slice(1)) {
    const [, name, version, source] = entry.match(/^\s*name = "(.*)"\r?\nversion = "(.*)"\r?\nsource = "(.*)"/) ?? [];
    if (source === "registry+https://github.com/rust-lang/crates.io-index") crates.add(name + " " + version);
  }
  const [root, ...deps] = report.trim().split("\n");
  if (!/^micro-client v[\w.+-]+ \(.+\)$/.test(root)) throw Error("Expected the Micro Cargo tree");
  for (const line of deps) {
    const pkg = /^([\w-]+) v([\w.+-]+)(?: \(proc-macro\))?(?: \(\*\))?$/.exec(line);
    if (!pkg || !crates.has(pkg[1] + " " + pkg[2])) throw Error("Unrecognised or non-crates.io dependency");
    add(pkg[1], pkg[2]);
  }
}

// Keep this allowlist in sync with public Google Maven / Maven Central groups.
// Reject project substitutions, unresolved edges and unknown sources locally.
const publicGroup = /^(?:androidx\.[\w.]+|com\.google\.(?:android\.material|errorprone|guava)|org\.(?:bouncycastle|jetbrains(?:\.kotlinx?)?|jspecify))$/;
function android(report, add) {
  const graph = /^releaseRuntimeClasspath - [^\n]+\n([\s\S]+?)\n\n/m.exec(report)?.[1];
  if (!graph || !/^\\--- /m.test(graph) || !/^BUILD SUCCESSFUL\b/m.test(report)) {
    throw Error("Expected a complete Gradle releaseRuntimeClasspath report");
  }
  for (const line of graph.split("\n")) {
    if (line.endsWith(" (c)")) continue; // Constraints are not installed artifacts.
    const pkg = /^[ |]*[+\\]--- ([\w.]+):([\w.-]+)(?::(\S+))?(?: -> ([\w.+-]+))?(?: \(\*\))?$/.exec(line);
    const version = pkg?.[4] ?? pkg?.[3]; // After an arrow Gradle prints the selected version.
    if (!pkg || !publicGroup.test(pkg[1]) || !/^\d[\w.+-]*$/.test(version)) {
      throw Error("Unresolved dependency or unexpected Maven group. Review the public group list.");
    }
    add(pkg[1] + ":" + pkg[2], version);
  }
}

async function audit(queries) {
  const response = await fetch("https://api.osv.dev/v1/querybatch", {
    method: "POST", redirect: "error", signal: AbortSignal.timeout(30000),
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ queries }),
  }).catch(() => { throw Error("OSV request timed out or the network is unavailable"); });
  if (response.status !== 200) throw Error("OSV returned HTTP " + response.status);
  const body = await response.json().catch(() => { throw Error("Unreadable OSV response"); });
  const results = body?.results;
  if (!Array.isArray(results) || results.length !== queries.length) throw Error("Incomplete OSV response");
  let matches = 0;
  for (const [index, result] of results.entries()) {
    const vulns = result?.vulns === undefined ? [] : result.vulns;
    if (!result || typeof result !== "object" || Array.isArray(result) || !Array.isArray(vulns)
        || Object.keys(result).some(key => key !== "vulns")) {
      throw Error("Incomplete or unexpected OSV result");
    }
    for (const vuln of vulns) {
      if (typeof vuln?.id !== "string" || !/^[\w.-]+$/.test(vuln.id)) throw Error("Invalid OSV ID");
      const { package: pkg, version } = queries[index];
      console.error("::error::" + pkg.name + " " + version + " https://osv.dev/vulnerability/" + vuln.id);
      matches++;
    }
  }
  console.log("OSV checked %d public dependencies and found %d advisory matches.", queries.length, matches);
  return matches ? 1 : 0;
}

const target = process.argv[2];
if (target !== "rust" && target !== "android") throw Error("Pass rust or android and pipe the dependency report to stdin");
const ecosystem = target === "rust" ? "crates.io" : "Maven";
const packages = new Map();
const report = readFileSync(0, "utf8").replaceAll("\r\n", "\n");
(target === "rust" ? rust : android)(report, (name, version) => {
  packages.set(name + " " + version, { package: { ecosystem, name }, version });
});
if (!packages.size) throw Error("Empty dependency report");
try {
  process.exitCode = await audit([...packages.values()]);
} catch (error) {
  console.warn("::warning::OSV audit incomplete. " + error.message);
  process.exitCode = 2;
}
