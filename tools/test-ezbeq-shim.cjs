// Host regression for the script in the ezBEQ page. Run: node --test tools/test-ezbeq-shim.cjs
const {test} = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const {gzipSync} = require('node:zlib');

class Socket extends EventTarget {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  readyState = Socket.OPEN;
  send() {}
}

function open(answers) {
  const element = {style: {}, firstChild: {style: {}}, setAttribute() {}};
  const context = vm.createContext({
    URL, Response, Blob, DecompressionStream, AbortController, MessageEvent, setTimeout, clearTimeout,
    console: {log() {}, error() {}},
    navigator: {onLine: true},
    indexedDB: {open() { throw Error('no storage'); }},
    matchMedia: () => ({matches: true, addEventListener() {}}),
    MutationObserver: class { observe() {} disconnect() {} },
    document: {currentScript: {src: 'http://board/ezbeq-shim.js'}, createElement: () => element, addEventListener() {}},
    WebSocket: Socket,
    fetch: async url => answers[url]?.() ?? new Response('', {status: 404}),
  });
  context.window = context;
  vm.runInContext(fs.readFileSync(path.join(__dirname, '../app-esp32/static/ezbeq-shim.js'), 'utf8'), context);
  return new context.WebSocket('ws://board/ws');
}

test('the site supplies the film list while the board replaces its own', async () => {
  const films = [{id: '12', title: 'A film', overview: ''}];
  const socket = open({
    'http://board/database.json': () => new Response('{"error":"the film list is being updated"}', {status: 503}),
    'http://board/debug/updater': () => Response.json({updaterBaseUrl: 'http://site'}),
    'http://site/database.json.gz': () => new Response(gzipSync(JSON.stringify(films))),
  });
  const answer = new Promise(resolve => socket.addEventListener('message', event => resolve(JSON.parse(event.data))));
  socket.send('load catalogue');
  assert.deepEqual(await answer, {message: 'CatalogueEntries', data: films});
});
