import { chmod, copyFile, mkdir, stat } from 'node:fs/promises';
import { createRequire } from 'node:module';
import path from 'node:path';

const require = createRequire(import.meta.url);
const systems = { darwin: 'apple-darwin', win32: 'pc-windows-msvc', linux: 'unknown-linux' };
const architectures = { arm64: 'aarch64', x64: 'x86_64' };
const arch = architectures[process.arch];
const system = systems[process.platform];
if (!arch || !system) throw new Error(`지원하지 않는 환경: ${process.platform}/${process.arch}`);

const versionedPackage = require.resolve(`@openai/codex-${process.platform}-${process.arch}/package.json`, {
  paths: [path.dirname(require.resolve('@openai/codex/package.json'))]
});
const linux = process.platform === 'linux';
const vendorTriple = `${arch}-${system}${linux ? '-musl' : ''}`;
const targetTriple = `${arch}-${system}${linux ? '-gnu' : ''}`;
const suffix = process.platform === 'win32' ? '.exe' : '';
const source = path.join(path.dirname(versionedPackage), 'vendor', vendorTriple, 'bin', `codex${suffix}`);
const target = path.join('binaries', `codex-${targetTriple}${suffix}`);
await mkdir('binaries', { recursive: true });
await copyFile(source, target);
await chmod(target, 0o755);
console.log(`공식 Codex 준비: ${target} (${(await stat(target)).size} bytes)`);
