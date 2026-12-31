// Discord changes its web client every day or two, and RustCord introduces itself as that
// client does. RustCord looks the build number up by itself; everything else is written into
// crates/discord/src/ by hand (fingerprint.rs, http.rs, gateway.rs). This reads the public web
// client, without an account, and says what changed there since it was last looked at.
//
//   node .github/web-client/look.mjs           what changed, against seen.json beside this
//   node .github/web-client/look.mjs --keep    the same, and seen.json becomes what is there now
//
// It ends with 0 when nothing changed, 1 when something did, 2 when it couldn't look.
// .github/workflows/web-client.yml does the first once a day; it is part of a release too.
//
// What it finds is for reading and deciding, not for copying: fingerprint.rs says which of the
// web client's fields (its integrity checks and its telemetry) RustCord leaves out on purpose.
import { readFile, writeFile } from "node:fs/promises";

const SITE = "https://discord.com";
const SEEN = new URL("seen.json", import.meta.url);
const FINGERPRINT = new URL("../../crates/discord/src/fingerprint.rs", import.meta.url);
const BROWSER =
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36";

async function get(path) {
  const answer = await fetch(SITE + path, {
    headers: { "User-Agent": BROWSER, "Accept-Language": "en-US,en;q=0.9" },
    signal: AbortSignal.timeout(60_000),
  });
  if (!answer.ok) throw new Error(`${path} answered ${answer.status}`);
  return answer.text();
}

const sorted = (values) => [...new Set(values)].sort();
const all = (code, pattern) => sorted([...code.matchAll(pattern)].map((match) => match[1]));

/** The `{…}` around `at`. */
function around(code, at) {
  let start = at;
  for (let depth = 0; start >= 0; start--) {
    if (code[start] === "}") depth++;
    if (code[start] === "{" && depth-- === 0) break;
  }
  let end = start;
  for (let depth = 0; end < code.length; end++) {
    if (code[end] === "{") depth++;
    if (code[end] === "}" && --depth === 0) break;
  }
  return start < 0 ? "" : code.slice(start, end + 1);
}

/** The names in the object that holds `what`, those of objects in it too. */
function names(code, what) {
  const at = code.search(what);
  return at < 0 ? null : all(around(code, at), /[{,]([a-z][a-z0-9_]*):/g);
}

/** Everything that matters to RustCord, by name. `null`: it isn't where it used to be. */
function facts(page, web, first, build) {
  const environment = (name) => page.match(new RegExp(`"${name}":"?([^",}]*)`))?.[1] ?? null;
  const number = (code, pattern) => Number(code.match(pattern)?.[1]) || null;
  // (From the first property that is set to the end of the call that sets the last ones.)
  const buildAt = web.indexOf(".client_build_number=");
  const properties = buildAt < 0 ? null : web.slice(web.lastIndexOf(".os=", buildAt) - 1, web.indexOf("));", buildAt));
  const options = web.match(/\{[^{}]*bugReporterEnabled:![01][^{}]*\}/)?.[0];
  return {
    "API version": environment("API_VERSION"),
    "API address": environment("API_ENDPOINT"),
    "gateway address": environment("GATEWAY_ENDPOINT"),
    "where RustCord looks up the build number": build ? "as before" : null,
    "capabilities": number(web, /\bcapabilities:(\d+),properties\b/),
    "capabilities, first connection": number(first, /\bcapabilities:(\d+),properties\b/),
    "IDENTIFY": names(web, /\bcapabilities:\d+,properties\b/),
    "IDENTIFY, first connection": names(first, /\bcapabilities:\d+,properties\b/),
    "properties added to IDENTIFY": names(web, /\bis_fast_connect:!1/),
    "X-Super-Properties": properties && all(properties, /(?:[\w)]\.|[{,])([a-z][a-z0-9_]+)(?:=(?!=)|:)/g),
    "X-Debug-Options": options ? all(options, /(\w+):!0/g) : null,
    "request headers": all((web + first).toLowerCase(), /["'`](x-[a-z][a-z0-9-]*[a-z0-9])["'`]/g),
    "gateway messages": gatewayMessages(web),
    "heartbeat": web.match(/\bver:\d+,reasons\b/)?.[0] ?? null,
    "gateway compression": all(web, /getAlgorithm\(\)\{return"(\w+-stream)"\}/g),
  };
}

/** The gateway's messages with their numbers, from the list that has the heartbeat in it. */
function gatewayMessages(web) {
  const at = web.search(/\w\[\w\.QOS_HEARTBEAT=\d+\]/);
  if (at < 0) return null;
  const list = web.slice(Math.max(0, at - 4000), at + 1500);
  return all(list, /\w\[\w\.([A-Z_]+=\d+)\]="/g);
}

/** What is different, one line each. */
function differences(before, now) {
  const lines = [];
  for (const name of sorted([...Object.keys(before), ...Object.keys(now)])) {
    const [was, is] = [before[name] ?? null, now[name] ?? null];
    if (JSON.stringify(was) === JSON.stringify(is)) continue;
    if (Array.isArray(was) && Array.isArray(is)) {
      const added = is.filter((value) => !was.includes(value)).map((value) => `\`${value}\` is new`);
      const gone = was.filter((value) => !is.includes(value)).map((value) => `\`${value}\` is gone`);
      lines.push(`- **${name}**: ${[...added, ...gone].join(", ")}`);
    } else if (is === null) {
      lines.push(`- **${name}**: not found any more, where it was \`${was}\``);
    } else {
      lines.push(`- **${name}**: \`${is}\`, was \`${was}\``);
    }
  }
  return lines;
}

async function look() {
  const page = await get("/app");
  const script = (name) => {
    const path = page.match(new RegExp(`"(/assets/${name}\\.[0-9a-f]+\\.js)"`))?.[1];
    if (!path) throw new Error(`the page names no ${name} script`);
    return get(path);
  };
  const [web, first, errors] = await Promise.all([script("web"), script("fast-connect"), script("sentry")]);
  const build = Number(errors.match(/"buildNumber","(\d+)"/)?.[1]) || null;
  return { build, now: facts(page, web, first, build) };
}

try {
  const { build, now } = await look();
  const seen = JSON.parse(await readFile(SEEN, "utf8"));
  const code = await readFile(FINGERPRINT, "utf8");
  const ours = (name) => Number(code.match(new RegExp(`const ${name}: u64 = ([\\d_]+)`))[1].replaceAll("_", ""));
  const lines = differences(seen, now);
  if (now.capabilities && now.capabilities !== ours("CAPABILITIES")) {
    lines.push(`- RustCord says it has the capabilities \`${ours("CAPABILITIES")}\`, the web client \`${now.capabilities}\``);
  }
  console.log(`Discord's web client is on build ${build ?? "?"}; RustCord starts from ${ours("CLIENT_BUILD_NUMBER")}.\n`);
  console.log(lines.length ? lines.join("\n") : "Nothing that RustCord follows has changed.");
  if (process.argv.includes("--keep")) await writeFile(SEEN, `${JSON.stringify(now, null, 2)}\n`);
  process.exitCode = lines.length ? 1 : 0;
} catch (error) {
  console.error(`Couldn't look at Discord's web client: ${error.message}`);
  process.exitCode = 2;
}
