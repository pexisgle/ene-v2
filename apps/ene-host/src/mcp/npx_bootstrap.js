'use strict';
// npm runs a package binary through `cmd` when its bin is a `.cmd` shim, which
// reopens the console window the host suppresses. Spawn the program behind the
// shim instead: the same arguments, stdio and error handling, no shell.
const { existsSync, readFileSync } = require('fs');
const path = require('path');
const { createRequire } = require('module');
const npx = path.resolve(process.argv[1]);
const SHIM = /(?:"%_prog%"|"%~?dp0%[\\/]node\.exe")\s+(.*?)"%~?dp0%[\\/]+([^"]+)"\s+%\*/i;

// `[executable, prefixArgs, ...]` for a direct spawn of `command`, or null.
const direct = (command, env = process.env) => {
  const key = Object.keys(env).find((name) => name.toLowerCase() === 'path') || 'PATH';
  const dirs = String(env[key] ?? '').split(path.delimiter).filter(Boolean);
  const names = /\.\w+$/.test(command) ? [command] : [`${command}.exe`, `${command}.cmd`];
  for (const file of dirs.flatMap((dir) => names.map((name) => path.resolve(dir, name))).filter(existsSync)) {
    if (!/\.cmd$/i.test(file)) return [file, []];
    const match = SHIM.exec(readFileSync(file, 'utf8'));
    const main = match && path.resolve(path.dirname(file), match[2]);
    if (main && existsSync(main)) return [process.execPath, [...match[1].trim().split(/\s+/).filter(Boolean), main]];
  }
  return null;
};

// Runs npm's own spawn, direct whenever the shell only existed for a `.cmd` shim.
const patched = (spawn, command, args, options = {}, extra) => {
  const shell = options.shell;
  const shelled = !shell || shell === true || /^cmd(?:\.exe)?$/i.test(path.basename(String(shell).trim()));
  const inherits = options.stdio === undefined || options.stdio === 'inherit';
  const target = shelled && inherits && extra?.event === 'npx' ? direct(command, options.env) : null;
  if (!target) return spawn(command, args, options, extra);
  return spawn(target[0], [...target[1], ...args], { ...options, shell: false, windowsHide: true }, extra);
};

if (process.platform === 'win32') {
  try {
    // npm's run-script has already assembled PATH, package variables and signals.
    const npm = createRequire(npx);
    const run = createRequire(createRequire(npm.resolve('libnpmexec')).resolve('@npmcli/run-script'));
    const spawnFile = run.resolve('@npmcli/promise-spawn');
    const spawn = run(spawnFile);
    require.cache[spawnFile].exports = Object.assign((...call) => patched(spawn, ...call), spawn);
  } catch (error) {
    // Other npm layouts can still run through the regular CLI.
    if (error.code !== 'MODULE_NOT_FOUND') throw error;
  }
}

require(npx);
