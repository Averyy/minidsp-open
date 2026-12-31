// Host regressions for the offline status page. Run: node --test tools/test-status-page.cjs
const {test} = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

function page() {
  const elements = new Map();
  class Element {
    constructor(fragment = false) { this.children = []; this.fragment = fragment; this.textContent = ''; this.classes = new Set(); this.classList = {add: value => this.classes.add(value)}; this.replacements = 0; }
    replaceChildren(...children) { this.children = children; this.replacements++; }
    append(...children) { this.children.push(...children); }
    querySelectorAll() { return this.children.flatMap(label => label.children).filter(box => box.checked); }
    appendChild(child) { this.children.push(...(child.fragment ? child.children : [child])); }
  }
  const document = {
    getElementById(id) { if (!elements.has(id)) elements.set(id, new Element()); return elements.get(id); },
    createElement: () => new Element(), createDocumentFragment: () => new Element(true),
  };
  const context = vm.createContext({document, setTimeout() {}, fetch() { throw Error('unexpected fetch'); }});
  const html = fs.readFileSync(require('node:path').join(__dirname, '../app-esp32/static/status.html'), 'utf8');
  const script = html.match(/<script>([\s\S]*?)<\/script>/)[1].replace('pollRattle(); pollDevice();', '');
  vm.runInContext(script, context);
  return {context, element: id => document.getElementById(id), evaluate: code => vm.runInContext(code, context)};
}

function run(step, playing = true) {
  return {playing, current: playing ? {step, steps:4096, label:'40 Hz @ -35 dB', cycle:0, cycles:64, phase:'tone', remainingSec:1} : undefined,
    last:{startedAtUs:1, state:playing ? 'playing' : 'completed', schedule:{frequenciesHz:Array.from({length:64}, (_, i) => 20+i), volumesDb:[-35], cycles:64, leadInSamples:12000, toneSamples:24000, gapSamples:0, sampleRate:48000}}};
}

test('fast rattle poll refreshes shared busy state at completion', async () => {
  const p = page(); p.context.status = run(30); p.evaluate('playBusy = true; render(status)');
  const paths = [];
  p.context.fetch = async path => {
    paths.push(path);
    return {ok:true, json:async () => path.endsWith('/play') ? {playing:false} : run(30, false)};
  };
  await p.evaluate('pollRattle()');
  assert.ok(paths.includes('/devices/0/play'));
  assert.equal(p.element('playback').textContent, 'Idle');
  p.context.status = run(30); p.evaluate('playBusy = true; render(status)');
  assert.equal(p.element('playback').textContent, 'Rattle running');
  p.context.status = {playing:false}; p.evaluate('render(status)');
  assert.equal(p.element('playback').textContent, '/play running');
});

test('maximum schedule renders at most 31 rows and skips unchanged polls', () => {
  const p = page();
  for (const step of [0, 2000, 4095]) {
    p.context.status = run(step); p.evaluate('render(status)');
    const list = p.element('schedule');
    assert.ok(list.children.length <= 31);
    assert.equal(p.element('schedule-position').textContent, `Step ${step+1} of 4096`);
    assert.equal(list.start, Math.max(0, step-10)+1);
    assert.equal(list.children.filter(child => child.classes.has('current')).length, 1);
    const replacements = list.replacements;
    p.evaluate('render(status)');
    assert.equal(list.replacements, replacements);
  }
});

test('known sources use readable names and unknown names are preserved', () => {
  const p = page();
  for (const [input, expected] of Object.entries({Usb:'USB', Toslink:'TOSLINK', Spdif:'S/PDIF', Analog:'Analog', Bluetooth:'Bluetooth'})) {
    p.context.source = input;
    assert.equal(p.evaluate('displaySource(source)'), expected);
  }
  for (const source of ['toString', '__proto__']) {
    p.context.source = source;
    assert.equal(p.evaluate('displaySource(source)'), source);
  }
});

test('fractional volume is rejected before submitting or confirming playback', async () => {
  // Submit reloads /settings for the current ceiling; nothing else may be fetched.
  for (const volume of ['-35.2', '-10.2']) {
    const p = page(); p.evaluate('connected = true');
    const paths = [], confirms = [];
    p.context.fetch = async (path, options = {}) => {
      paths.push(`${options.method ?? 'GET'} ${path}`);
      return {ok:true, status:200, json:async () => ({maxVolumeDb:null})};
    };
    p.context.confirm = text => { confirms.push(text); return true; };
    p.element('volumes').value = volume; p.element('tones').value = '40';
    await p.element('form').onsubmit({preventDefault() {}});
    assert.equal(p.element('message').textContent, 'Volumes must use multiples of 0.5 dB.');
    assert.deepEqual(paths, ['GET /settings']);
    assert.deepEqual(confirms, []);
  }
});

test('outputs for BEQ filters are offered only when the inputs hold too few', async () => {
  const p = page();
  let stored = {inputBands:10, outputCount:4, outputs:[], serial:1}, saved;
  p.context.fetch = async (path, options = {}) => {
    assert.equal(path, '/settings/beq-outputs');
    if (options.method === 'POST') stored = {...stored, ...(saved = JSON.parse(options.body))};
    return {ok:true, status:200, json:async () => stored};
  };
  await p.evaluate('readBeq(1)');
  assert.equal(p.element('beq').hidden, true);
  stored = {inputBands:0, outputCount:4, outputs:[1], serial:2};
  await p.evaluate('readBeq(2)');
  assert.equal(p.element('beq').hidden, false);
  const boxes = p.element('beq-outputs').children.map(label => label.children[0]);
  assert.deepEqual(boxes.map(box => box.checked), [false, true, false, false]);
  boxes[3].checked = true;
  await p.element('beq-form').onsubmit({preventDefault() {}});
  assert.deepEqual(saved, {outputs:[1, 3], serial:2});
});
