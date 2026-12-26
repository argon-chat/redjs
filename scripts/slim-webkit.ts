// Packs the pinned JavaScriptCore prebuilt for builds that only link it: include/ and lib/ without
// debug information, the builtin table sources the Unix archives omit, and the licenses.
//
//   bun scripts/slim-webkit.ts --platform windows-amd64 --out dist
//
// webkit-slim.yml runs it for every platform and publishes the release pins.txt names (slim.*). The
// output depends only on pins.txt, the Rust toolchain (its rust-objcopy) and Bun. Needs GNU tar.

import { cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { command, digest, download, extractKnownTar, filesUnder, readPins, ROOT, setup } from "./setup.ts";
import { stripCodeView } from "./strip-codeview.ts";

const LICENSES = {
  "JavaScriptCore-LGPL.txt": "Source/JavaScriptCore/COPYING.LIB",
  "WebKit-BSD.txt": "Source/WebCore/LICENSE-APPLE",
  "ICU.txt": "Source/WTF/icu/LICENSE",
};
const EXTRA_LIBS = new Set(["jsc.lib", "testFFI.lib", "testaot.lib"]);

const { values } = parseArgs({ options: { platform: { type: "string" }, out: { type: "string", default: "dist" } } });
const pins = readPins();
const platform = values.platform ?? "";
if (platform !== "windows-amd64" && !pins[`webkit.${platform}.asset`]) throw new Error("--platform <a platform of pins.txt>");
const out = resolve(values.out);
const version = pins["webkit.version"]!;

/** The full prebuilt, from a setup run or fetched the same way. */
async function fullPrebuilt(): Promise<string> {
  if (platform !== "windows-amd64") {
    await setup({ platform });
    return join(ROOT, "prebuilt", `bun-webkit-${platform}`);
  }
  const directory = join(ROOT, "prebuilt/bun-webkit");
  if (existsSync(join(directory, "lib/JavaScriptCore.lib"))) return directory;
  mkdirSync(join(ROOT, "prebuilt"), { recursive: true });
  const archive = join(ROOT, "prebuilt", pins["webkit.asset"]!);
  await download(
    `https://github.com/oven-sh/WebKit/releases/download/${pins["webkit.tag"]}/${pins["webkit.asset"]}`,
    archive,
    pins["webkit.sha256"]!,
  );
  extractKnownTar(archive, directory, ["bun-webkit/include", "bun-webkit/lib"]);
  rmSync(archive);
  return directory;
}

const full = await fullPrebuilt();
const configuration = await Bun.file(join(full, "include/cmakeconfig.h")).text();
if (!configuration.includes(`#define BUN_WEBKIT_VERSION "${version}"`)) throw new Error(`${full} is not engine ${version}`);

const host = /^host: (.+)$/m.exec(command(["rustc", "-vV"]))![1]!.trim();
const sysroot = command(["rustc", "--print", "sysroot"]).trim();
const objcopy = join(sysroot, "lib/rustlib", host, "bin", `rust-objcopy${process.platform === "win32" ? ".exe" : ""}`);
// On Linux it loads the toolchain's libLLVM.
const toolEnv = { ...process.env, LD_LIBRARY_PATH: join(sysroot, "lib") };

mkdirSync(out, { recursive: true });
const work = mkdtempSync(join(out, ".slim-"));
try {
  const root = join(work, "bun-webkit");
  mkdirSync(join(root, "lib"), { recursive: true });
  cpSync(join(full, "include"), join(root, "include"), { recursive: true });
  for (const name of readdirSync(join(full, "lib")).sort()) {
    const library = join(full, "lib", name);
    if (EXTRA_LIBS.has(name) || !statSync(library).isFile()) continue;
    if (platform === "windows-amd64") await Bun.write(join(root, "lib", name), stripCodeView(await Bun.file(library).bytes()));
    else command([objcopy, "--strip-debug", library, join(root, "lib", name)], toolEnv);
  }
  for (const [name, source] of Object.entries(LICENSES)) {
    mkdirSync(join(root, "licenses"), { recursive: true });
    await download(`https://raw.githubusercontent.com/oven-sh/WebKit/${version}/${source}`, join(root, "licenses", name));
  }
  writeFileSync(
    join(root, "SLIM.txt"),
    `JavaScriptCore, WTF, bmalloc and ICU of oven-sh/WebKit ${version}\n` +
      `(${platform}, release ${pins["webkit.tag"]}), without debug information.\n` +
      `Source: https://github.com/oven-sh/WebKit/tree/${version}\n` +
      `Packed by https://github.com/argon-chat/redjs scripts/slim-webkit.ts. Licenses: licenses/.\n`,
  );

  // Names, not directories, in byte order: the same archive on every machine.
  const list = join(work, "files");
  writeFileSync(list, filesUnder(root).sort().map((name) => `bun-webkit/${name}\n`).join(""));
  const tar = join(work, "slim.tar");
  command([
    "tar", "--create", "--format=gnu", "--mtime=@0", "--owner=0", "--group=0", "--numeric-owner", "--mode=0644",
    "--force-local", "--file", tar, "--directory", work, "--files-from", list,
  ]);
  const archive = join(out, `webkit-slim-${platform}.tar.gz`);
  await Bun.write(archive, Bun.gzipSync(await Bun.file(tar).bytes(), { level: 9 }));
  console.log(`${await digest(archive)}  webkit-slim-${platform}.tar.gz  ${Math.round(statSync(archive).size / 1e6)} MB`);
} finally {
  rmSync(work, { recursive: true, force: true });
}
