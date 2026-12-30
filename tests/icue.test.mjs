import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';

const invoked = [];
globalThis.window = new EventTarget();
globalThis.window.__TAURI__ = {core: {invoke: async (name, args) => { invoked.push([name, args]); return name === 'icue_socket' ? 9 : 'done'; }, Channel: class {}}};
globalThis.localStorage = {store: {}, getItem(k) { return this.store[k] ?? null; }, setItem(k, v) { this.store[k] = String(v); }};
globalThis.CustomEvent ??= class extends Event { constructor(type, init) { super(type); this.detail = init?.detail; } };
const {registerFrame, handleMessage, packageState} = await import('../ui/package-bridge.js');
const {settingValues} = await import('../ui/package-settings.js');
const {permissionSummary} = await import('../ui/package-manifest.js');
const {icueScale} = await import('../ui/original-widgets.js');
const read = file => readFile(new URL(file, import.meta.url), 'utf8');

function frameFor(options) {
  const posted = [], frame = new EventTarget();
  frame.contentWindow = {postMessage: message => posted.push(message)};
  const unregister = registerFrame(frame, {viewer: 'v', feed: 'pkg-9', kind: 'plugin.icue.demo', title: 'Demo', permissions: ['icue', 'settings'], placement: 'slot-7', ...options});
  frame.dispatchEvent(new Event('load'));
  const command = async (name, args) => {
    await handleMessage(unregister.entry, {dashledge: 1, type: 'command', id: 7, name, args});
    return posted.at(-1);
  };
  return {frame, entry: unregister.entry, command};
}

const COMMANDS = ['fetch', 'asset', 'socket', 'send', 'close', 'storage', 'write', 'key', 'sensors', 'media', 'control', 'read', 'link'];

test('a widget that isn’t an iCUE import gets none of its commands', async () => {
  const {command, entry} = frameFor({permissions: ['settings', 'metrics', 'links']});
  invoked.length = 0;
  for (const name of COMMANDS) assert.ok((await command('icue.' + name, {url: 'https://a.example', path: 'a.json', stream: 9})).error, name);
  assert.equal(invoked.length, 0, 'nothing reached Rust');
  assert.equal(packageState(entry).placement, undefined);
});

test('an import can’t name another command, viewer or widget', async () => {
  const {command, entry} = frameFor();
  invoked.length = 0;
  for (const name of ['icue.allow', 'icue.secret', 'icue.access', 'icue.toString', 'icue.', 'icue_allow'])
    assert.ok((await command(name, {id: 'x', origin: 'https://a.example', allow: true})).error, name);
  assert.equal(invoked.length, 0);
  await command('icue.fetch', {url: 'https://a.example/x', id: 'pkg-1', viewer: 'other', headers: [['A', 'b', 'c']], body: 5});
  assert.deepEqual(invoked.at(-1), ['icue_fetch', {id: 'pkg-9', viewer: 'v', ask: {url: 'https://a.example/x', method: '', headers: [['A', 'b']], body: null}}]);
  assert.equal(packageState(entry).placement, 'slot-7');
});

test('its own files are the only ones it can read by path', async () => {
  const {command} = frameFor(), original = globalThis.fetch, asked = [];
  globalThis.fetch = async url => { asked.push(url); return {ok: true, arrayBuffer: async () => new ArrayBuffer(2)}; };
  try {
    for (const path of ['../x.js', 'a/../../x', '/etc/passwd', 'a//b', '.hidden', 'a?b', 'a%2f..', '', 'https://a.example'])
      assert.ok((await command('icue.asset', {path})).error, path);
    assert.equal(asked.length, 0);
    assert.equal((await command('icue.asset', {path: 'data/x.json'})).error, undefined);
    assert.deepEqual(asked, ['/widget-view/pkg-9/data/x.json']);
  } finally { globalThis.fetch = original; }
});

test('controlling media and opening a page need a tap in the widget', async () => {
  const {command} = frameFor();
  invoked.length = 0;
  assert.ok((await command('icue.control', {action: 'next'})).error);
  assert.ok((await command('icue.link', {url: 'https://a.example'})).error);
  assert.equal(invoked.length, 0);
});

test('a widget sends only on a socket it opened', async () => {
  const {command} = frameFor(), other = frameFor();
  await command('icue.socket', {url: 'wss://a.example', protocols: []});
  invoked.length = 0;
  assert.ok((await other.command('icue.send', {stream: 9, text: 'x'})).error);
  assert.ok((await command('icue.send', {stream: 10, text: 'x'})).error);
  assert.equal(invoked.length, 0);
  assert.equal((await command('icue.send', {stream: 9, text: 'x'})).error, undefined);
  await command('icue.close', {stream: 9});
  assert.ok((await command('icue.send', {stream: 9, text: 'x'})).error, 'closed');
});

test('colours, pictures and keys keep only the values they can hold', () => {
  const schema = [{id: 'c', type: 'color', default: '#ff0000'}, {id: 'i', type: 'image'}, {id: 's', type: 'secret'}];
  assert.deepEqual(settingValues(schema, {c: 'red', i: 'https://a.example/x.png', s: 'my actual key'}), {c: '#ff0000', i: '', s: ''}, 'a key typed into the layout is never kept');
  const good = {c: '#00FF00', i: 'a'.repeat(32), s: 'dls_' + '0'.repeat(32)};
  assert.deepEqual(settingValues(schema, good), good);
});

test('the install sheet says what an import reaches, and what won’t work', () => {
  const lines = permissionSummary({permissions: ['icue', 'settings'], settings: [{id: 's', type: 'secret'}],
    icue: {network: ['https://api.example.com', 'http://localhost:3749'], files: [{path: '<Documents>/notes', folder: true}], plugins: ['sensors', 'media'], gaps: ['Game frame rates aren’t available.']}}).join('\n');
  for (const part of ['Made for iCUE', 'api.example.com', 'localhost:3749', 'blocked until you allow it', '<Documents>/notes', 'temperatures', 'only if you turn that on', 'Game frame rates'])
    assert.ok(lines.includes(part), part + '\n' + lines);
});

test('an import is laid out at the display’s own pixels', () => {
  assert.equal(icueScale({native: true, width: 2560, height: 720}), 1);
  assert.equal(icueScale({native: true, width: 1280, height: 360}), 0.5);
  assert.equal(icueScale({native: true, width: 720, height: 2560}), 1, 'on its side');
  assert.equal(icueScale({native: false}), 0.75);
});

test('the runtime runs no text as code and takes messages only from its host', async () => {
  const runtime = await read('../ui/icue-runtime.js');
  assert.doesNotMatch(runtime, /\beval\(|new Function|\.innerHTML|insertAdjacentHTML|document\.write/);
  assert.match(runtime, /event\.source !== window\.parent/);
});
