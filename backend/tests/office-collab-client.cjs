const assert = require('node:assert/strict');
const fs = require('node:fs');
const {test} = require('node:test');
const vm = require('node:vm');

test('only editors autosave, live downgrades discard pending edits, and revocation stops writes', () => {
  class Socket {
    static OPEN = 1;
    constructor() { socket = this; }
    readyState = Socket.OPEN;
    sent = [];
    send(bytes) { this.sent.push(Array.from(bytes)); }
    frame(...bytes) { this.onmessage({data: Uint8Array.from(bytes)}); }
  }
  let socket, saved = 0, timerId = 0;
  const timers = new Map(), statuses = [], roles = [];
  const canvas = new EventTarget();
  const context = {
    window: {}, navigator: {onLine: true}, location: {protocol: 'http:', host: 'localhost'},
    WebSocket: Socket, CustomEvent, crypto, TextEncoder, TextDecoder, addEventListener() {},
    setInterval() {}, clearInterval() {},
    clearTimeout(id) { timers.delete(id); },
    setTimeout(run, delay) { const id = ++timerId; timers.set(id, {run, delay}); return id; }
  };
  vm.runInNewContext(fs.readFileSync(require('node:path').join(__dirname, '../../frontend/shared/office-collab.js'), 'utf8'), context);
  const client = context.window.SantolvCollab.connect({
    app: 'wordcraft', canvas, node: 'document', status: value => statuses.push(value),
    onRole: value => roles.push(value), onSave: () => { saved++; },
  });
  const send = (kind, detail) => canvas.dispatchEvent(new CustomEvent('wordcraft:collab-' + kind, {detail}));
  let replacements = 0;
  canvas.addEventListener('wordcraft:collab-replace', () => { replacements++; });
  send('opened', {seed: [1, 2, 3], sv: [0]});
  socket.onopen();
  socket.frame(0x81, 2, ...new Uint8Array(16).fill(0xff), 1, 2, 3);
  assert.deepEqual(roles, [2]);
  const announce = editable => socket.frame(0x84, ...new TextEncoder().encode(JSON.stringify({
    connection: '00112233445566778899001122334455', user: 'other', editable
  })));
  announce(false);
  send('local', {sv: [0], bytes: [1, 2, 3]});
  assert.equal(client.pending(), true);
  const update = socket.sent.findLast(([tag]) => tag === 0x02);
  socket.frame(0x83, ...update.slice(1, 17));
  const autosave = [...timers.values()].find(timer => timer.delay === 4000);
  assert(autosave, 'a reader with a lower connection id cannot block the editor');
  autosave.run();
  assert.equal(saved, 1);

  send('local', {sv: [0], bytes: [7, 8, 9]});
  socket.frame(0x88, 1);
  assert.equal(client.pending(), false);
  assert.equal(socket.sent.at(-1)[0], 0x05);
  assert.equal(statuses.at(-1), 'readonly');
  const sent = socket.sent.length;
  send('local', {sv: [0], bytes: [7, 8, 9]});
  assert.equal(socket.sent.length, sent);
  socket.frame(0x87, 1, 2, 3);
  assert.equal(replacements, 2);

  socket.frame(0x88, 2);
  assert.equal(socket.sent.at(-1)[0], 0x05);
  socket.frame(0x87, 1, 2, 3);
  assert.equal(replacements, 3);
  socket.frame(0x86, ...new TextEncoder().encode('access_revoked'));
  assert.equal(statuses.at(-1), 'revoked');
  assert.deepEqual(roles, [2, 1, 2, 0]);
  send('local', {sv: [0], bytes: [7, 8, 9]});
  assert.equal(client.pending(), false);
});
