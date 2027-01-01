import {createServer} from 'node:http';
import {readFile} from 'node:fs/promises';
import {pathToFileURL} from 'node:url';

const pages = {
  '/status':'status', '/update':'firmware', '/login':'login',
  '/setup':'setup', '/setup-saved':'setup-saved', '/setup-error':'setup-error'
};
const scenarios = {
  normal:'status', playing:'status', disconnected:'status', unreachable:'status',
  'password-set':'status', 'update-available':'update', writing:'update', rebooting:'update',
  'rolled-back':'update', 'setup-with-networks':'setup', 'setup-without-networks':'setup',
  'no-input-filters':'status', 'few-input-filters':'status', muted:'status', audio:'status', finishing:'status', completed:'status', 'test-error':'status',
  'update-failed':'update'
};
const aliases = {
  'board-unreachable':'unreachable', password:'password-set', update:'update-available',
  networks:'setup-with-networks', 'no-networks':'setup-without-networks',
  'setup-empty':'setup-without-networks', 'setup-networks':'setup-with-networks'
};
const networks = [['Listening Room','strong'],['Cedar & Pine','strong'],['Studio Guest','fair',true],['Upstairs','weak']];
const release = '0.3.1';
const escape = s => s.replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;');

async function page(name, empty, message = 'The board couldn’t save this network. Check the network name and try again.') {
  const html = await readFile(new URL('../app-esp32/static/' + name + '.html',import.meta.url),'utf8');
  if (name === 'setup-error') return html.replace('{{message}}',() => escape(message));
  if (name === 'setup-saved') return html.replaceAll('{{address}}','minidsp-912345.local:5380');
  if (name !== 'setup') return html;
  const entry = html.match(/<!-- (.+) -->/)[1];
  const list = networks.map(([ssid, strength, open]) => {
    const row = open ? entry.replace('Secured','Open network').replace('#lock','#open') : entry;
    return row.replace('#strong','#' + strength).replace('Strong signal',strength + ' signal').replaceAll('Studio',() => escape(ssid));
  });
  return html.replace('{{networks}}',() => empty ? '' : list.join(''));
}

function testRun({frequenciesHz,volumesDb,toneSec,gapSec,cycles}, time) {
  return {startedAtUs:time * 1000,state:'playing',schedule:{
    frequenciesHz,volumesDb,cycles,sampleRate:48000,leadInSamples:12000,
    toneSamples:Math.round(toneSec * 48000),gapSamples:Math.round(gapSec * 48000)
  }};
}

function playback(run) {
  if (!run || run.state !== 'playing') return {playing:false,last:run};
  const s = run.schedule;
  const elapsed = (Date.now() - run.startedAtUs / 1000) * s.sampleRate / 1000 - s.leadInSamples;
  const span = s.toneSamples + s.gapSamples;
  const step = Math.max(0, Math.floor(elapsed / span));
  const pass = Math.floor(step / s.frequenciesHz.length);
  const steps = s.frequenciesHz.length * s.volumesDb.length * s.cycles;
  if (run.stopAt || step >= steps) {
    if (run.stopAt ? Date.now() < run.stopAt : elapsed < steps * span + s.sampleRate) return {playing:true,last:run};
    run.state = run.stopAt ? 'stopped' : 'completed';
    return {playing:false,last:run};
  }
  const within = elapsed % span;
  const gap = within >= s.toneSamples;
  const remaining = elapsed < 0 ? -elapsed : (gap ? span : s.toneSamples) - within;
  return {playing:true,last:run,current:{
    label:`${s.frequenciesHz[step % s.frequenciesHz.length]} Hz @ ${s.volumesDb[pass % s.volumesDb.length]} dB`,
    step,steps,cycles:s.cycles,cycle:Math.floor(pass / s.volumesDb.length),
    phase:elapsed < 0 ? 'leadIn' : gap ? 'gap' : 'tone',remainingSec:remaining / s.sampleRate
  }};
}

function initial(scenario) {
  const now = Date.now();
  const hasUpdate = ['update-available','writing','rebooting','rolled-back','update-failed'].includes(scenario);
  const board = {
    scenario,boot:now - 93784000,maxVolumeDb:-10,password:scenario === 'password-set' ? 'studio' : '',
    signedIn:true,version:'0.2.1',build:'5bccea9',latest:hasUpdate ? release : '0.2.1',
    checked:93000,lastInvalidSlot:scenario === 'rolled-back',failed:scenario === 'update-failed',
    setup:scenario.startsWith('setup-'),
    device:{'no-input-filters':'DDRC24','few-input-filters':'4x10HD'}[scenario] ?? '2x4HD',
    beq:{inputBands:{'no-input-filters':0,'few-input-filters':5}[scenario] ?? 10,
      outputCount:scenario === 'few-input-filters' ? 8 : 4,outputs:[]}
  };
  if (scenario === 'writing') board.update = now - 4000;
  if (scenario === 'rebooting') board.update = now - 10000;
  if (['playing','finishing','completed','test-error'].includes(scenario)) {
    board.run = testRun({frequenciesHz:[20,25,31.5,40,50,63,80,100,125,160,200],volumesDb:[-35,-30],toneSec:4,gapSec:1,cycles:3},now - 16500);
    if (scenario === 'finishing') board.run.stopAt = now + 6000;
    if (scenario === 'completed') board.run.state = 'completed';
    if (scenario === 'test-error') Object.assign(board.run,{state:'failed',error:'USB connection lost.',volumeRestoreError:'Check the volume before playing music.'});
  }
  return board;
}

function firmware(board) {
  const now = Date.now();
  const elapsed = now - board.update;
  const progress = {state:'idle',bytesWritten:0,totalBytes:2100000,error:null};
  if (board.failed) Object.assign(progress,{state:'failed',error:'Download interrupted. Check WiFi and try again.'});
  if (board.update) {
    if (elapsed < 10000) Object.assign(progress,{state:'writing',bytesWritten:elapsed * 210});
    else if (elapsed < 13000) progress.state = 'rebooting';
    else if (elapsed < 21000) return null;
    else Object.assign(board,{version:release,build:'d279ad4',boot:now,update:null,checked:0,latest:release});
  }
  const {version,build,lastInvalidSlot} = board;
  return {version,build,lastInvalidSlot,runningSlot:version === release ? 'ota_1' : 'ota_0',slotState:'valid',
    uptimeSec:Math.floor((now - board.boot)/1000),progress,
    latest:{version:board.latest,updateAvailable:version !== board.latest,releaseNotesUrl:null,checkedAtUptimeSec:board.checked,error:null}};
}

export function createBoard() {
  let board = initial('normal');
  return async function handle(req,res) {
    const url = new URL(req.url,'http://127.0.0.1');
    const path = url.pathname.replace(/\.html$/,'');
    const post = req.method === 'POST';
    function send(data, status = 200) {
      const html = typeof data === 'string';
      res.writeHead(status,{'Content-Type':(html ? 'text/html' : 'application/json') + '; charset=utf-8','Cache-Control':'no-store'});
      res.end(html ? data : JSON.stringify(data));
    }
    const fail = (error,status = 400) => send({error},status);
    try {
      const choice = url.searchParams.get('scenario');
      if (choice) {
        const name = Object.hasOwn(aliases,choice) ? aliases[choice] : choice;
        if (!Object.hasOwn(scenarios,name)) return fail('Unknown scenario');
        board = initial(name);
      }
      const {scenario} = board;
      if (!post) {
        if (path === '/' && !choice && !board.setup) {
          return send('<!doctype html><title>Mock board</title><h1>miniDSP-Open previews</h1><p>The ezBEQ app is separate. The mock password is studio.</p>' +
            Object.entries(scenarios).map(([s,p]) => `<p><a href="/${p}?scenario=${s}">${s}</a></p>`).join('') +
            '<a href="/login?scenario=password-set&next=/status">Log in</a>');
        }
        const name = path === '/' ? (board.setup ? 'setup' : pages['/' + scenarios[scenario]]) :
          url.pathname === '/firmware.html' ? 'firmware' : pages[path];
        if (name) {
          board.setup = name.startsWith('setup');
          return send(await page(name,scenario === 'setup-without-networks',url.searchParams.get('message') ?? undefined));
        }
      }
      if (scenario === 'unreachable') return fail('Board offline',503);
      const fw = firmware(board);
      if (!fw) return fail('Restarting',503);
      if (board.password && !board.signedIn && path !== '/login' && path !== '/api/wifi/connect') return fail('Please log in',401);
      const connected = scenario !== 'disconnected';
      const rattle = playback(board.run);
      const playing = scenario === 'audio' || rattle.playing;
      if (post && path === '/firmware') {
        let size = 0;
        for await (const chunk of req) size += chunk.length;
        if (!size) return fail('Choose a firmware file.');
        Object.assign(board,{update:Date.now() - 10000,failed:false,lastInvalidSlot:false});
        return send({});
      }
      let raw = '';
      if (post) for await (const chunk of req) raw += chunk;
      if (post && path === '/api/wifi/connect') {
        const form = new URLSearchParams(raw);
        if (!form.get('ssid') || form.getAll('ssid').length !== 1) return send(await page('setup-error'),400);
        board.ssid = form.get('ssid');
        board.password ||= form.get('board_password') || '';
        board.setup = false;
        return send(await page('setup-saved'));
      }
      const data = raw ? JSON.parse(raw) : {};
      if (post && path === '/login') {
        if (!board.password) return fail('No password',400);
        if (data.password !== board.password) return fail('Incorrect password',401);
        board.signedIn = true;
        return send({});
      }
      switch (req.method + ' ' + path) {
        case 'POST /logout':
          board.signedIn = false;
          return send({});
        case 'GET /debug/info':
          return send({firmware:board.version,uptime_secs:fw.uptimeSec,
            wifi:{connected:true,ssid:board.ssid || networks[0][0],rssi:-58,ip:'192.168.1.40'},
            usb:connected ? {connected,device:board.device,serial:912345} : {connected}});
        case 'GET /devices/0':
          if (playing || !connected) return fail(playing ? 'Audio is playing' : 'USB disconnected',playing ? 409 : 503);
          return send({master:{preset:0,source:'Toslink',volume:-32.5,mute:scenario === 'muted'}});
        case 'GET /settings':
          return send({maxVolumeDb:board.maxVolumeDb});
        case 'POST /settings':
          board.maxVolumeDb = data.maxVolumeDb;
          return send({maxVolumeDb:board.maxVolumeDb});
        case 'GET /settings/beq-outputs':
          return send({...board.beq, serial:912345});
        case 'POST /settings/beq-outputs':
          if (scenario === 'few-input-filters' && board.beq.outputs.some(n => !data.outputs.includes(n))) return fail('Clear the loaded films first. Their filters would stay on the outputs you remove.',409);
          board.beq.outputs = data.outputs;
          return send({...board.beq, serial:912345});
        case 'GET /settings/password':
          return send({passwordSet:!!board.password});
        case 'POST /settings/password':
          if (board.password && data.current !== board.password) return fail('Incorrect current password.');
          board.password = data.clear ? '' : data.new;
          board.signedIn = !board.password;
          return send({passwordSet:!!board.password});
        case 'GET /devices/0/play':
          return send({playing});
        case 'GET /devices/0/rattle':
          return send(rattle);
        case 'POST /devices/0/rattle':
          if (playing || !connected) return fail('Test unavailable.',409);
          if (!data.frequenciesHz?.length || data.frequenciesHz.some(n => n <= 0)) return fail('Choose frequencies above 0 Hz.');
          if (!data.volumesDb?.length || data.volumesDb.some(n => n > (board.maxVolumeDb ?? 0))) return fail('Check the maximum volume.');
          board.run = testRun(data,Date.now());
          return send(board.run);
        case 'POST /devices/0/rattle/stop':
          if (rattle.playing) board.run.stopAt ||= Date.now() + 1200;
          return send(playback(board.run));
        case 'GET /firmware':
          return send(fw);
        case 'POST /firmware/check':
          board.checked = fw.uptimeSec;
          board.latest = release;
          return send({});
        case 'POST /firmware/update':
          Object.assign(board,{update:Date.now(),failed:false,lastInvalidSlot:false});
          return send({});
        default: return fail('Unknown request',404);
      }
    } catch (e) {
      if (e instanceof SyntaxError) return fail('Invalid JSON');
      console.error(e);
      fail('Mock board error',500);
    }
  };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const port = Number(process.argv[2]);
  if (!Number.isInteger(port) || port < 0 || port > 65535) throw Error('Usage: node tools/mock-board.mjs PORT');
  const server = createServer(createBoard());
  const host = process.argv[3] || '127.0.0.1';
  server.listen(port,host,() => console.log('http://' + host + ':' + server.address().port + '/'));
}
