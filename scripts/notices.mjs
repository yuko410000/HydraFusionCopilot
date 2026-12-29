// Package only. The program and its runtime installer need no Node.js.
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const project = fileURLToPath(new URL('../', import.meta.url));
const [target, output] = process.argv.slice(2);
if (!target?.match(/^x86_64-(pc-windows-(gnu|msvc)|unknown-linux-gnu)$/) || !output) {
  throw new Error('Expected a supported Rust target and output file');
}
const { packages } = JSON.parse(process.argv[4] ? fs.readFileSync(process.argv[4], 'utf8').replace(/^\uFEFF/,'') : execFileSync('cargo', [
  'metadata', '--locked', '--offline', '--filter-platform', target, '--format-version', '1',
], { cwd: project, encoding: 'utf8', maxBuffer: 32 * 1024 * 1024 }));
const extras = {
  'ahp': 'agent-host-protocol',
  'ahp-types': 'agent-host-protocol',
  'clipboard-win': 'clipboard-win',
  'opentelemetry': 'opentelemetry',
  'ts-rs': 'ts-rs',
  'ts-rs-macros': 'ts-rs',
  // Dual licensed. This revision distributes no LICENSE or NOTICE file.
  'eventsource-stream': 'rust-LICENSE-APACHE',
};
const notices = new Map();
const index = [];
function include(file) {
  const body = fs.readFileSync(file, 'utf8').replace(/^\uFEFF/, '').replaceAll('\r\n', '\n').trimEnd();
  if (!body.trim() || body.includes('\0') || body.includes('\ufffd')) {
    throw new Error('Invalid notice in ' + path.basename(file));
  }
  if (!notices.has(body)) notices.set(body, notices.size + 1);
  return notices.get(body);
}
function list(name, license, files) {
  const identifiers = [...new Set(files.map(include))];
  if (!identifiers.length || !license) throw new Error('Missing license text for ' + name);
  index.push(name + '  |  ' + license + '  |  [' + identifiers.join(', ') + ']');
}
function collect(dir, descend = false) {
  const found = [];
  for (const file of fs.readdirSync(dir, { withFileTypes: true }).sort((a,b) => a.name.localeCompare(b.name, 'en'))) {
    const location = path.join(dir, file.name);
    if (file.isFile() && /^(licen[cs]es?|copying|notice|copyright|third[-_ ]?party[-_ ]?notices?)([-_. ][\w.-]+)?$/i.test(file.name)
        && !/\.(rs|c|h|html|sh|py|go|cmake|in)$/i.test(file.name)) found.push(location);
    if (file.isDirectory() && (descend || /^licen[cs]es$/i.test(file.name))) {
      found.push(...collect(location, true));
    }
  }
  return found;
}
list('Rust standard library', 'MIT OR Apache-2.0', ['COPYRIGHT','LICENSE-APACHE','LICENSE-MIT']
  .map(n => path.join(project, 'third-party', 'rust-' + n + '.txt')));
for (const pkg of packages.sort((a,b) => a.id.localeCompare(b.id, 'en'))) {
  if (pkg.name === 'HydraFusionCopilot') continue;
  const root = path.dirname(pkg.manifest_path);
  const codex = pkg.name.startsWith('codex-') && !pkg.source;
  const files = pkg.name === 'copilot-sdk' ? [path.join(project, 'upstream/copilot-sdk/LICENSE')]
    : codex ? ['LICENSE','NOTICE'].map(n => path.join(project, 'upstream/codex', n))
    : collect(root, ['aws-lc-sys', 'libz-sys', 'curl-sys', 'ring', 'zstd-sys'].includes(pkg.name));
  if (pkg.license_file) files.push(path.resolve(root, pkg.license_file));
  if (!files.length && Object.hasOwn(extras, pkg.name)) {
    files.push(path.join(project, 'third-party', extras[pkg.name] + '.txt'));
  }
  const version = pkg.name === 'copilot-sdk' ? '2.0.16 (Rust checkout)' : pkg.version;
  const license = pkg.name === 'eventsource-stream' ? 'Apache-2.0 (selected)' : pkg.license;
  list(pkg.name + ' ' + version, license, files);
}
const sections = [
  'HydraFusionCopilot | Third-party notices',
  'Includes build and test dependencies. Each line identifies the relevant license texts by number.',
  'The GitHub Copilot runtime is downloaded separately under its publisher’s terms.',
  ...index.sort(), '',
];
for (const [body, id] of notices) sections.push('======== [' + id + '] ========', '', body, '');
fs.writeFileSync(output, sections.join('\n'), { flag: 'wx' });
console.log('Components ' + index.length + ' | distinct notices ' + notices.size);
