// cargo's runner for wasm32-wasip1 test binaries, on the WASI that Node carries, so nothing is
// installed: `node wasi-run.mjs <binary.wasm> [test args]`. The working directory is opened at its
// own path, so the absolute paths a test builds from CARGO_MANIFEST_DIR resolve inside the guest.
import { readFile } from "node:fs/promises";
import { argv, cwd, env, exit } from "node:process";
import { WASI } from "node:wasi";

const [binary, ...args] = argv.slice(2);
const wasi = new WASI({
  version: "preview1",
  args: [binary, ...args],
  env,
  preopens: { [cwd()]: cwd() },
  returnOnExit: true,
});
const module = await WebAssembly.compile(await readFile(binary));
const instance = await WebAssembly.instantiate(module, wasi.getImportObject());
exit(wasi.start(instance));
