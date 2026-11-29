// Real-time collaboration client for the ArtCraft editors (WordCraft, GridCraft, DeckCraft,
// PdfCraft). The editor keeps a Yrs document mirroring its own model and talks to this client over
// `<app>:collab-…` events on its canvas; this client owns the WebSocket to the suite's
// collaboration server (`/api/v1/collab/{node}`, same origin, cookie session).
//
// - Every local edit is an operation with its own id, queued until the server acknowledges it
//   (it is then stored): retried with the same id after a reconnection, so it is applied once.
// - Edits made offline stay queued and are sent when the connection returns; the server's
//   changes made meanwhile are fetched with the client's state vector (`Hello`/`Sync`).
// - The first editor of a document seeds it from the Drive file; the server accepts one seed only,
//   so two people opening a new document at once never duplicate its content.
// - Autosave: one connected editor (the one with the lowest connection id) writes the Drive file a
//   few seconds after changes stop, so the file follows the shared document.
(() => {
  'use strict';
  const PING_MS = 25000, AUTOSAVE_MS = 4000, RETRY_MAX_MS = 15000;
  const EMPTY_STATE_VECTOR = new Uint8Array([0]);

  function uuidBytes() {
    const hex = crypto.randomUUID().replace(/-/g, '');
    return Uint8Array.from(hex.match(/../g), h => parseInt(h, 16));
  }
  function hex(bytes) {
    return Array.from(bytes, b => b.toString(16).padStart(2, '0')).join('');
  }
  function frame(tag, ...parts) {
    const size = 1 + parts.reduce((n, p) => n + p.length, 0);
    const out = new Uint8Array(size);
    out[0] = tag;
    let at = 1;
    for (const part of parts) { out.set(part, at); at += part.length; }
    return out;
  }

  /// Start collaborating on `node` with the editor on `canvas` (app id `app`). `status(state)`
  /// reports 'connecting' | 'saving' | 'saved' | 'offline' | 'readonly' | 'error'; `onSave` is
  /// called when this client should write the Drive file.
  function connect({app, canvas, node, status, onSave}) {
    const queue = [];                  // [{id: hex, op: Uint8Array, bytes, seed}]
    let ws = null, synced = false, role = 0, connection = '', stateVector = EMPTY_STATE_VECTOR;
    let seed = null, awaiting = null, retry = 1000, pingTimer = null, saveTimer = null, closed = false;
    const members = new Set();

    const tell = (kind, detail) => canvas.dispatchEvent(new CustomEvent(app + ':collab-' + kind, {detail}));
    const report = () => {
      if (!ws || ws.readyState !== WebSocket.OPEN || !synced) return status(ws ? 'connecting' : 'offline');
      if (role === 1) return status('readonly');
      status(queue.length ? 'saving' : 'saved');
    };
    const send = bytes => { if (ws && ws.readyState === WebSocket.OPEN) ws.send(bytes); };
    const sendOp = item => send(item.seed ? frame(0x06, item.op, item.bytes) : frame(0x02, item.op, item.bytes));
    // The lowest connection id among the editors present writes the file.
    const leader = () => role >= 2 && [...members, connection].sort()[0] === connection;
    const changed = () => {
      clearTimeout(saveTimer);
      saveTimer = setTimeout(() => { if (leader() && !queue.length) onSave(); }, AUTOSAVE_MS);
    };

    function open() {
      if (closed) return;
      ws = new WebSocket((location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/api/v1/collab/' + encodeURIComponent(node));
      ws.binaryType = 'arraybuffer';
      report();
      ws.onopen = () => {
        retry = 1000;
        // The first time, ask for everything: an empty answer means this editor seeds the
        // document. Afterwards, ask for what is missing since the last state.
        send(frame(0x01, new Uint8Array([1]), synced ? stateVector : EMPTY_STATE_VECTOR));
        clearInterval(pingTimer);
        pingTimer = setInterval(() => send(new Uint8Array([0x04])), PING_MS);
      };
      ws.onmessage = event => receive(new Uint8Array(event.data));
      ws.onclose = () => {
        clearInterval(pingTimer);
        ws = null;
        members.clear();
        report();
        if (!closed) setTimeout(open, retry);
        retry = Math.min(retry * 2, RETRY_MAX_MS);
      };
    }

    function welcome(diff) {
      if (!synced) {
        if (diff.length <= 2) {
          // Nobody has opened this document collaboratively yet: this editor's file is the seed.
          queue.unshift({id: '', op: uuidBytes(), bytes: seed, seed: true});
          queue[0].id = hex(queue[0].op);
        } else {
          // The shared document wins over this copy of the file; edits made before it arrived
          // belong to the file's copy and are dropped.
          queue.length = 0;
          tell('replace', {bytes: diff});
        }
        synced = true;
      } else if (diff.length > 2) {
        tell('remote', {bytes: diff});
      }
      // Presence, so the others know this editor is here (autosave is shared by presence).
      send(frame(0x03, new TextEncoder().encode('{}')));
      for (const item of queue) sendOp(item);
      report();
    }

    function receive(data) {
      const body = data.subarray(1);
      switch (data[0]) {
        case 0x81:
          role = body[0];
          connection = hex(body.subarray(1, 17));
          welcome(body.subarray(17));
          break;
        case 0x82: {
          const count = (body[0] << 8) | body[1];
          tell('remote', {bytes: body.subarray(2 + 16 * count)});
          changed();
          break;
        }
        case 0x83: {
          const id = hex(body.subarray(0, 16));
          const at = queue.findIndex(item => item.id === id);
          if (at >= 0) queue.splice(at, 1);
          changed();
          report();
          break;
        }
        case 0x84: {
          try {
            const who = JSON.parse(new TextDecoder().decode(body));
            const id = String(who.connection || '').replace(/-/g, '');
            if (who.left) members.delete(id);
            else if (id && !members.has(id)) {
              members.add(id);
              // Answer a newcomer once, so it learns this editor is here too.
              send(frame(0x03, new TextEncoder().encode('{}')));
            }
          } catch { /* presence is informative */ }
          break;
        }
        case 0x86: {
          const code = new TextDecoder().decode(body);
          if (code === 'already_seeded') {
            // Someone else seeded it first: take the shared document instead.
            queue.splice(queue.findIndex(item => item.seed), 1);
            awaiting = 'replace';
            send(frame(0x05, EMPTY_STATE_VECTOR));
          } else if (code === 'read_only') {
            role = 1;
            queue.length = 0;
            report();
          } else if (code === 'rate_limited' || code === 'busy') {
            // Sent again after a pause; the server applies each operation once.
            setTimeout(() => { for (const item of queue) sendOp(item); }, 1000);
          } else if (['access_revoked', 'session_ended'].includes(code)) {
            closed = true;
            status('error', code);
          }
          break;
        }
        case 0x87:
          if (awaiting === 'replace') { awaiting = null; queue.length = 0; tell('replace', {bytes: body}); }
          else if (body.length > 2) tell('remote', {bytes: body});
          changed();
          break;
      }
    }

    canvas.addEventListener(app + ':collab-opened', event => {
      seed = new Uint8Array(event.detail.seed);
      stateVector = new Uint8Array(event.detail.sv);
      open();
    }, {once: true});
    canvas.addEventListener(app + ':collab-local', event => {
      stateVector = new Uint8Array(event.detail.sv);
      const op = uuidBytes();
      const item = {id: hex(op), op, bytes: new Uint8Array(event.detail.bytes), seed: false};
      queue.push(item);
      if (synced) sendOp(item);
      report();
    });
    canvas.addEventListener(app + ':collab-state', event => { stateVector = new Uint8Array(event.detail.sv); });
    canvas.addEventListener(app + ':collab-missing', event => {
      stateVector = new Uint8Array(event.detail.sv);
      send(frame(0x05, stateVector));
    });
    canvas.addEventListener(app + ':collab-stopped', () => { closed = true; ws?.close(); status('stopped'); });
    // The file (or a change to it) is too large to share: it is edited and saved alone.
    canvas.addEventListener(app + ':collab-unavailable', () => { closed = true; ws?.close(); queue.length = 0; status('unavailable'); });
    addEventListener('online', () => { if (!ws && !closed) { retry = 1000; open(); } });
    return {
      /// Edits not yet stored by the server (closing now would lose them).
      pending: () => queue.length > 0,
    };
  }

  window.SantolvCollab = {connect};
})();
