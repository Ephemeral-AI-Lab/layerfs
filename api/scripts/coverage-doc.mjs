// Generates the call-by-front-end matrix of docs/architecture/api/calls/coverage.md
// from the three front ends' own call lists:
//   Node    the package's `table` and its bound functions
//   CLI     `layerfs help <family> <call>`, whose first line is the call's usage
//   MCP     the generated tool list of api/mcp, and the profile that lists it
//   node api/scripts/coverage-doc.mjs          rewrite the generated block
//   node api/scripts/coverage-doc.mjs --check  exit 1 when the block is not what the front ends give,
//                                              or when a front end disagrees with the Node table
// It needs the built addon and the built command (`LAYERFS_CLI`, default target/debug/layerfs,
// or under CARGO_TARGET_DIR). A missing one is an error, never an empty column.
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { bucketOf, tools as toolsOfProfile } from "../mcp/src/profiles.js";
import { toolFor, toolsOf } from "../mcp/src/tools.js";

const root = fileURLToPath(new URL("../../", import.meta.url));
export const document = join(root, "docs/architecture/api/calls/coverage.md");
const BEGIN = "<!-- BEGIN GENERATED: api/scripts/coverage-doc.mjs -->";
const END = "<!-- END GENERATED -->";

const FUNCTION = "function";
const piped = (arg) => arg.kind === "content" || arg.kind === "json";
const nameOf = (spec) => `${spec.family}.${spec.call}`;
const shape = (list) => list.map((arg) => `${arg.optional ? "?" : ""}${arg.name}`).join(", ");

/** Where the command is: an error naming what to set when it is not. */
export function locate(env = process.env) {
  const target = env.CARGO_TARGET_DIR ? resolve(root, env.CARGO_TARGET_DIR) : join(root, "target");
  const cli = env.LAYERFS_CLI || join(target, "debug", "layerfs");
  if (!existsSync(cli)) throw new Error(`the layerfs command is not built: ${cli} (cargo build -p layerfs-cli, or set LAYERFS_CLI)`);
  return { cli };
}

/** Each front end's own view of the calls: `{ node, cli, mcp }`. */
export async function collect({ cli }) {
  const node = await import("../node/src/index.js");
  const toolName = (spec) => `${spec.family}_${spec.call}`;
  const view = {
    node: { table: node.table, bound: node.table.filter((s) => typeof node.default[s.family]?.[s.call] === "function").map(nameOf) },
    mcp: {
      tools: Object.fromEntries(toolsOf(node.table).map((tool) => [tool.name, tool])),
      work: toolsOfProfile(node.table, "work").map(toolName),
      admin: toolsOfProfile(node.table, "admin").map(toolName),
    },
  };
  view.cli = {};
  for (const family of node.families) {
    // the family's help lists its calls (`  <call>  <what it does>`); each
    // call's own help starts with its usage line (V22)
    const help = spawnSync(cli, ["help", family], { encoding: "utf8", timeout: 60_000 });
    if (help.error || help.status !== 0) throw new Error(`layerfs help ${family} failed: ${help.error ?? help.stderr}`);
    const calls = help.stdout.split("\n").flatMap((line) => line.match(/^  (\S+)  /)?.[1] ?? []);
    for (const call of calls) {
      const one = spawnSync(cli, ["help", family, call], { encoding: "utf8", timeout: 60_000 });
      if (one.error || one.status !== 0) throw new Error(`layerfs help ${family} ${call} failed: ${one.error ?? one.stderr}`);
      const found = one.stdout.split("\n")[0].match(/^layerfs (\S+) (\S+)(.*)$/);
      if (!found) continue;
      // a call's shell name has `-` for its `_` (`machine load-image`)
      const name = `${found[1]}.${found[2].replaceAll("-", "_")}`;
      view.cli[name] = parseCliUsage(found[3]);
    }
  }
  return view;
}

const GREP_FLAGS = { after_context: "-A N", before_context: "-B N", context: "-C N" };
const PATCH_USAGE = "--patch [<file>|-]";
// The doctors' own switch with the words it takes, as `fail_on_words` in
// api/crates/layerfs-cli/src/parse.rs prints it: a changed word is drift.
export const FAIL_ON_USAGE = "--fail-on never|error|warning|not_checked";

/** The positionals and switch spellings on the CLI's first help line. */
export function parseCliUsage(words) {
  const out = { positionals: [], options: [], from: false };
  // In order: optional positional, bracketed switch, bare switch, required
  // positional. Consume the inner brackets of a file-or-stdin switch with
  // its flag so <file> is never mistaken for a positional.
  const pattern = new RegExp([
    /\[(?<optionalPositional>\w[\w-]*)(?<variadic> \.\.\.)?\]/.source,
    /\[(?<bracketed>--[\w-]+|-[A-Za-z])(?: (?<bracketedValue>\[<[\w-]+>\|-\]|<[\w-]+>|[^\s[\]<>]+))?\](?<optionalRepeat>\.\.\.)?/.source,
    /(?<=\s)(?<bare>--[\w-]+|-[A-Za-z])(?: (?<bareValue><[\w-]+>|[^\s\][<-][^\s\][]*))?(?<requiredRepeat> \.\.\.)?(?=\s|$)/.source,
    /<(?<positional>[\w-]+)>/.source,
  ].join("|"), "g");
  for (const { groups } of words.matchAll(pattern)) {
    const {
      optionalPositional, variadic, positional,
      bracketed, bracketedValue, optionalRepeat, bare, bareValue, requiredRepeat,
    } = groups;
    const flag = bracketed ?? bare;
    if (flag === "--with") continue;
    if (optionalPositional || positional) {
      out.positionals.push({
        name: (optionalPositional ?? positional).replaceAll("-", "_"),
        optional: Boolean(optionalPositional),
        variadic: Boolean(variadic),
      });
    } else if (bracketed === "--from" && bracketedValue === "<file>") {
      // commit.diff's --from <ref> is an ordinary option.
      out.from = true;
    } else {
      // Track the value word of a short switch, the nested patch source and
      // the doctor's --fail-on choices.
      const word = bracketedValue ?? bareValue;
      const value = word && (flag.length === 2 || word.startsWith("[") || flag === "--fail-on") ? " " + word : "";
      const repeat = optionalRepeat || requiredRepeat ? " ..." : "";
      out.options.push(flag + value + repeat);
    }
  }
  return out;
}

/** The CLI shape the Node table implies, including CLI-only input routes. */
export function expectedCli(spec) {
  const grep = nameOf(spec) === "file.grep";
  const hasPaths = grep && spec.options.some((o) => o.name === "paths" && o.kind === "json");
  // file glob takes its extra globs as CLI positionals after the first,
  // "<pattern> [pattern ...]", in place of the SDK's patterns option
  const glob = nameOf(spec) === "file.glob";
  const hasPatterns = glob && spec.options.some((o) => o.name === "patterns" && o.kind === "json");
  const from = spec.args.some(piped);
  const options = spec.options
    .filter((o) => (o.kind !== FUNCTION || o.name === "on_progress") && !(hasPaths && o.name === "paths") && !(hasPatterns && o.name === "patterns"))
    .map((o) => {
      const flag = o.shell ?? (grep ? GREP_FLAGS[o.name] : undefined)
        ?? { on_progress: "--progress", message: "-m msg" }[o.name]
        ?? (grep && o.name === "ignore_case" ? "-i" : undefined)
        ?? "--" + o.name.replaceAll("_", "-");
      return flag + (o.repeat ? " ..." : "");
    });
  if (nameOf(spec) === "file.apply" && from) options.push(PATCH_USAGE);
  if (spec.call === "doctor") options.push(FAIL_ON_USAGE);
  return {
    positionals: spec.args.filter((a) => !piped(a)).flatMap((a) => [
      { name: a.name, optional: a.optional, variadic: hasPaths && a.name === "path" },
      ...(hasPatterns && a.name === "pattern" ? [{ name: "pattern", optional: true, variadic: true }] : []),
    ]),
    options,
    from,
  };
}

const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const describeCli = (v) => {
  const positionals = v.positionals.map((p) => (p.optional ? "[" + p.name + (p.variadic ? " ..." : "") + "]" : "<" + p.name + ">"));
  return positionals.join(" ") + " | " + v.options.join(" ") + (v.from ? " | --from <file>" : "");
};

/** The generated block for `view` (from `collect`) and the problems it found. */
export function render(view) {
  const problems = [];
  const table = view.node.table;
  const bound = new Set(view.node.bound);
  const names = new Set(table.map(nameOf));
  for (const name of Object.keys(view.cli)) {
    if (!names.has(name)) problems.push(`${name}: a call of a front end that the Node table does not have`);
  }
  const counts = { node: 0, cli: 0, mcp: 0 };
  const work = new Set(view.mcp.work);
  const admin = new Set(view.mcp.admin);
  const rows = table.map((spec) => {
    const name = nameOf(spec);
    const cell = (ok, why) => (ok ? "yes" : (problems.push(`${name}: ${why}`), "NO"));
    counts.node += bound.has(name);
    const node = cell(bound.has(name), "no Node function");
    const given = view.cli[name];
    const want = expectedCli(spec);
    const cliOk = given !== undefined && same(given, want);
    counts.cli += cliOk;
    const cli = cell(cliOk, given === undefined ? "no command" : `the command line differs: ${describeCli(given)} is not ${describeCli(want)}`);
    const built = toolFor(spec);
    const mcpTool = view.mcp.tools[built.name];
    const bucket = bucketOf(spec);
    const listed = { work: work.has(built.name), admin: admin.has(built.name) };
    const mcpProblem = mcpTool === undefined
      ? "no MCP tool"
      : !same(mcpTool.inputSchema, built.inputSchema) || mcpTool.description !== built.description
        ? "the MCP tool's schema or description differs from the table"
        : bucket === null
          ? "no MCP profile bucket"
          : bucket === "work" && !(listed.work && listed.admin)
              ? "the MCP work profile does not list it"
              : bucket === "admin" && (listed.work || !listed.admin)
                ? (listed.work ? "the MCP work profile lists an admin call" : "the MCP admin profile does not list it")
                : null;
    if (mcpProblem !== null) problems.push(`${name}: ${mcpProblem}`);
    else counts.mcp += 1;
    const mcp = mcpProblem !== null ? "NO" : bucket === "work" ? "yes" : "admin";
    const notes = [
      want.from ? "stdin/--from" : "",
      want.options.includes(PATCH_USAGE) ? "--patch" : "",
      spec.options.some((o) => o.name === "on_progress") ? "--progress" : "",
      want.options.includes(FAIL_ON_USAGE) ? "--fail-on" : "",
    ].filter(Boolean);
    const options = spec.options.map((o) => (o.kind === FUNCTION ? `${o.name}()` : o.name)).join(", ");
    return `| \`${name}\` | ${shape(spec.args) || "-"} | ${options || "-"} | ${node} | ${cli}${cli === "yes" && notes.length ? ` (${notes.join(", ")})` : ""} | ${mcp} |`;
  });
  const families = [...new Set(table.map((s) => s.family))];
  const lines = [
    BEGIN,
    "",
    `${table.length} calls in ${families.length} families, counted from the Node table. Calls present: Node ${counts.node}, CLI ${counts.cli}, MCP ${counts.mcp} (${work.size} in \`work\`, ${admin.size - work.size} admin only).`,
    "",
    `Front-end problems: ${problems.length === 0 ? "none" : problems.length}.`,
    ...problems.map((p) => `- ${p}`),
    "",
    "| Call | Positionals (`?` optional) | Options (`()` a function) | Node | CLI | MCP |",
    "| --- | --- | --- | --- | --- | --- |",
    ...rows,
    "",
    END,
  ];
  return { block: lines.join("\n"), problems };
}

/** `text` (the document) with its generated block replaced by `block`. */
export function splice(text, block) {
  const start = text.indexOf(BEGIN);
  const end = text.indexOf(END);
  if (start < 0 || end < start) throw new Error(`${document} has no "${BEGIN}" ... "${END}" block`);
  return text.slice(0, start) + block + text.slice(end + END.length);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { block, problems } = render(await collect(locate()));
  const current = readFileSync(document, "utf8");
  const next = splice(current, block);
  if (process.argv.includes("--check")) {
    if (next !== current) {
      console.error("coverage.md differs from the front ends' call lists; run node api/scripts/coverage-doc.mjs");
      process.exit(1);
    }
  } else {
    writeFileSync(document, next);
    console.log(`Wrote ${document}`);
  }
  if (problems.length > 0) {
    console.error(`${problems.length} front-end problem(s):\n${problems.join("\n")}`);
    process.exit(1);
  }
}
