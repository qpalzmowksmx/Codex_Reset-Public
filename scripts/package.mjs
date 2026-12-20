import { execFileSync } from 'node:child_process';
import { copyFile, mkdir, mkdtemp, readdir, readFile, rename, rm, rmdir } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { homedir, tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

// Build natively so the installer and the included Codex binary target the same OS.
const formats = {
  darwin: { directory: 'macos', bundle: 'dmg', suffix: '.dmg' },
  win32: { directory: 'windows', bundle: 'nsis', suffix: '-setup.exe' },
  linux: { directory: 'linux', bundle: 'appimage', suffix: '.AppImage' }
};
const format = formats[process.platform];
if (!format) throw new Error(`지원하지 않는 운영체제: ${process.platform}`);

const root = fileURLToPath(new URL('../', import.meta.url));
const config = JSON.parse(await readFile(path.join(root, 'tauri.conf.json'), 'utf8'));
const hostInfo = execFileSync('rustc', ['-vV'], { encoding: 'utf8' });
const host = /^host: (\S+)/m.exec(hostInfo)?.[1];
const arch = { arm64: 'aarch64', x64: 'x86_64' }[process.arch];
if (!arch || !host?.startsWith(`${arch}-`)) {
  throw new Error('Node.js와 Rust의 기본 CPU 아키텍처가 일치해야 합니다.');
}

const target = path.join(root, 'target');
const cli = createRequire(import.meta.url).resolve('@tauri-apps/cli/tauri.js');
const env = { ...process.env, CARGO_TARGET_DIR: target };
if (process.platform === 'win32' || process.platform === 'darwin') {
  // Keep the build user's home and checkout paths out of downloadable binaries.
  const flags = env.CARGO_ENCODED_RUSTFLAGS?.split('\x1f') ?? env.RUSTFLAGS?.split(/\s+/) ?? [];
  flags.push(
    `--remap-path-prefix=${homedir()}=/build/home`,
    `--remap-path-prefix=${path.resolve(env.CARGO_HOME || path.join(homedir(), '.cargo'))}=/cargo`,
    `--remap-path-prefix=${path.resolve(root)}=/src`,
  );
  if (process.platform === 'win32') flags.push('-Clink-arg=/PDBALTPATH:%_PDB%');
  env.CARGO_ENCODED_RUSTFLAGS = flags.filter(Boolean).join('\x1f');
}
execFileSync(process.execPath, [cli, 'build', '--ci', '--target', host, '--bundles', format.bundle], {
  cwd: root, env, stdio: 'inherit'
});

const bundles = path.join(target, host, 'release', 'bundle', format.bundle);
const candidates = (await readdir(bundles, { withFileTypes: true }))
  .filter(entry => entry.isFile() && entry.name.includes(`_${config.version}_`) && entry.name.endsWith(format.suffix));
if (candidates.length !== 1) {
  throw new Error(`${bundles}: ${config.version} 버전 패키지 1개가 필요합니다. 발견: ${candidates.length}`);
}

const name = candidates[0].name;
async function verifyMacImage(image) {
  const mount = await mkdtemp(path.join(tmpdir(), 'quota-dmg-'));
  let attached = false;
  try {
    execFileSync('hdiutil', ['attach', '-readonly', '-nobrowse', '-noautoopen', '-mountpoint', mount, image]);
    attached = true;
    const app = path.join(mount, `${config.productName}.app`);
    execFileSync('codesign', ['--verify', '--deep', '--strict', app]);
    const plist = path.join(app, 'Contents', 'Info.plist');
    const value = key => execFileSync('plutil', ['-extract', key, 'raw', '-o', '-', plist], { encoding: 'utf8' }).trim();
    if (value('CFBundleVersion') !== config.version || value('LSUIElement') !== 'true') {
      throw new Error('DMG의 빌드 번호 또는 Dock 비표시 설정이 잘못되었습니다.');
    }
  } finally {
    if (attached) execFileSync('hdiutil', ['detach', mount, '-force']);
    await rmdir(mount).catch(error => { if (error.code !== 'ENOENT') throw error; });
  }
}
const directory = path.join(root, 'dist', format.directory);
await mkdir(directory, { recursive: true });
const staging = await mkdtemp(path.join(directory, '.package-'));
try {
  const source = path.join(bundles, name);
  const staged = path.join(staging, name);
  if (process.platform === 'darwin') {
    // The default zlib DMG with the Codex sidecar exceeds GitHub's 100 MiB file limit.
    execFileSync('hdiutil', ['convert', '-quiet', '-format', 'ULMO', '-o', staged, source]);
    await verifyMacImage(staged);
  } else {
    await copyFile(source, staged);
  }
  await rename(staged, path.join(directory, name));
  console.log(`배포 파일: ${path.relative(root, path.join(directory, name))}`);
} finally {
  await rm(staging, { recursive: true, force: true });
}
