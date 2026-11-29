import { execFileSync } from 'node:child_process';
import { existsSync, rmSync } from 'node:fs';
import { resolve } from 'node:path';

const ABI_TO_TARGET = {
  'arm64-v8a': 'aarch64',
  'armeabi-v7a': 'armv7',
  x86: 'i686',
  x86_64: 'x86_64',
};

const APK = 'src-tauri/gen/android/app/build/outputs/apk/universal/debug/app-universal-debug.apk';

const run = (cmd, args) => execFileSync(cmd, args, { stdio: 'inherit' });
const adb = (...args) => execFileSync('adb', args, { encoding: 'utf8' }).trim();

const buildOnly = process.argv.includes('--build-only');
let abi = '';
try {
  abi = adb('shell', 'getprop', 'ro.product.cpu.abi');
} catch {
}

if (!abi) {
  if (buildOnly) {
    console.warn('no device connected, building for aarch64');
    abi = 'arm64-v8a';
  } else {
    console.error('no Android device connected, connect a device with USB debugging enabled.');
    process.exit(1);
  }
}

const target = ABI_TO_TARGET[abi];
if (!target) {
  console.error(`unsupported device ABI: ${abi || '(none)'}`);
  process.exit(1);
}

const apk = resolve(APK);
rmSync(apk, { force: true });

const tauri = process.platform === 'win32' ? 'npx.cmd' : 'npx';
run(tauri, ['tauri', 'android', 'build', '--debug', '--apk', '-t', target]);

if (!existsSync(apk)) {
  console.error(`apk not found: ${apk}`);
  process.exit(1);
}

if (buildOnly) {
  console.log(`built: ${apk}`);
  process.exit(0);
}

run('adb', ['shell', 'am', 'force-stop', 'com.syome.ukitouch']);
run('adb', ['install', '-r', apk]);
run('adb', ['shell', 'am', 'start', '-n', 'com.syome.ukitouch/.MainActivity']);


let pid = '';
for (let i = 0; i < 40; i++) {
  try {
    pid = adb('shell', 'pidof', 'com.syome.ukitouch');
  } catch {
  }

  if (pid) break;
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 250);
}

if (!pid) {
  console.error('app process not found');
  process.exit(1);
}

run('adb', ['logcat', `--pid=${pid}`]);
