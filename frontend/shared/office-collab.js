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
// - Autosave: one connected editor (the server-stamped room leader) writes the Drive file a
//   few seconds after changes stop, so the file follows the shared document.
// - Presence: where this user is (the editor's own terms, `<app>:collab-presence`) goes to the
//   others only when it changes, at most every PRESENCE_MS; the server stamps it with the user's
//   name and colour in the room and never stores it. The others' presence reaches the editor as
//   `<app>:collab-peers` and the page through `onPeers`.
// - Status: the editor shows the saving state the server confirms (`<app>:collab-status`): saved
//   (every operation acknowledged, so stored, and the file written), saving, offline or error.
(() => {
  'use strict';
  const PING_MS = 25000, AUTOSAVE_MS = 4000, RETRY_MAX_MS = 15000, PRESENCE_MS = 120;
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
  /// reports '' | 'connecting' | 'saving' | 'saved' | 'offline' | 'readonly' | 'error' (saving
  /// failed), and also 'revoked', 'stopped' and 'unavailable' when collaboration ends; `onSave`
  /// is called when this client should write the Drive file; `onPeers(list)` gets the others.
  function connect({app, canvas, node, status, onSave, onRole = () => {}, onPeers = () => {}}) {
    const queue = [];                  // [{id: hex, op: Uint8Array, bytes, seed}]
    let ws = null, synced = false, role = 0, connection = '', stateVector = EMPTY_STATE_VECTOR;
    let seed = null, awaiting = null, retry = 1000, pingTimer = null, saveTimer = null, closed = false;
    let everConnected = false, failed = false, writing = false, fileFailed = false, last = null;
    let presence = '{}', presenceTimer = null, presenceSent = 0, needsSave = false;
    const members = new Map();         // connection id → {user, name, color, state}

    const tell = (kind, detail) => canvas.dispatchEvent(new CustomEvent(app + ':collab-' + kind, {detail}));
    const report = () => {
      let state;
      if (closed) state = '';
      else if (!navigator.onLine) state = 'offline';
      else if (!ws || ws.readyState !== WebSocket.OPEN || !synced) state = everConnected || !ws ? 'offline' : 'connecting';
      else if (role === 1) state = 'readonly';
      else if (awaiting === 'replace') state = 'saving';
      else if (failed || fileFailed) state = 'error';
      else state = queue.length || writing ? 'saving' : 'saved';
      if (state === last) return;
      last = state;
      tell('status', {state});
      status(state);
    };
    const peers = () => {
      const list = [...members].map(([id, m]) => ({connection: id, ...m}));
      tell('peers', {json: JSON.stringify(list)});
      onPeers(list);
    };
    const send = bytes => { if (ws && ws.readyState === WebSocket.OPEN) ws.send(bytes); };
    const sendOp = item => { if (role >= 2) send(item.seed ? frame(0x06, item.op, item.bytes) : frame(0x02, item.op, item.bytes)); };
    const sendPresence = () => {
      if (!synced) return;
      presenceSent = Date.now();
      send(frame(0x03, new TextEncoder().encode(presence)));
    };
    // The server stamps `leader` on the first editor connection in the room (see the
    // presence frames): that editor writes the file. While no flagged editor is present in
    // this client's view (its own presence is never echoed back), an editor with no other
    // editable peer present is the leader.
    const leader = () => {
      if (role < 2) return false;
      const flagged = [...members].find(([, member]) => member.leader);
      if (flagged) return flagged[0] === connection;
      return ![...members].some(([id, member]) => id !== connection && member.editable);
    };
    const scheduleSave = () => {
      clearTimeout(saveTimer);
      if (needsSave && synced && leader() && !queue.length && !closed && !writing && awaiting !== 'replace') {
        saveTimer = setTimeout(() => {
          if (!queue.length && leader() && ws?.readyState === WebSocket.OPEN) onSave();
        }, AUTOSAVE_MS);
      }
    };
    const changed = () => { needsSave = true; scheduleSave(); };
    function restore() {
      if (awaiting === 'replace') return;
      awaiting = 'replace';
      send(frame(0x05, EMPTY_STATE_VECTOR));
    }
    function setRole(next) {
      if (role === next) return;
      const previous = role;
      role = next;
      onRole(role);
      if (role === 1) {
        if (queue.length) restore();
        queue.length = 0;
      } else if (previous === 1) {
        restore();
      }
      scheduleSave();
      report();
    }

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
        peers();
        report();
        if (!closed) setTimeout(open, retry);
        retry = Math.min(retry * 2, RETRY_MAX_MS);
      };
    }

    function welcome(diff) {
      if (!synced) {
        if (diff.length <= 2 && role >= 2) {
          // Nobody has opened this document collaboratively yet: this editor's file is the seed.
          queue.unshift({id: '', op: uuidBytes(), bytes: seed, seed: true});
          queue[0].id = hex(queue[0].op);
        } else if (diff.length > 2) {
          // The shared document wins over this copy of the file; edits made before it arrived
          // belong to the file's copy and are dropped.
          queue.length = 0;
          tell('replace', {bytes: diff});
        }
        synced = true;
      } else if (diff.length > 2 && awaiting !== 'replace') {
        tell('remote', {bytes: diff});
      }
      if (awaiting === 'replace') send(frame(0x05, EMPTY_STATE_VECTOR));
      everConnected = true;
      // Presence, so the others know this editor is here and where (autosave is shared by it).
      sendPresence();
      for (const item of queue) sendOp(item);
      report();
    }

    function receive(data) {
      const body = data.subarray(1);
      switch (data[0]) {
        case 0x81:
          connection = hex(body.subarray(1, 17));
          setRole(body[0]);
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
          failed = false;
          changed();
          report();
          break;
        }
        case 0x84: {
          try {
            const who = JSON.parse(new TextDecoder().decode(body));
            const id = String(who.connection || '').replace(/-/g, '');
            if (!id) break;
            if (who.left) { members.delete(id); scheduleSave(); }
            else {
              const known = members.get(id);
              members.set(id, {user: String(who.user || ''), name: String(who.name || ''), color: String(who.color || ''), state: who.state ?? null, editable: who.editable === true, leader: who.leader === true});
              if (!known || known.editable !== who.editable) scheduleSave();
              // Answer a newcomer once, so it learns this editor is here too, and where.
              if (!known) sendPresence();
            }
            peers();
          } catch { /* presence is informative */ }
          break;
        }
        case 0x86: {
          const code = new TextDecoder().decode(body);
          if (code === 'already_seeded') {
            // Someone else seeded it first: take the shared document instead.
            const index = queue.findIndex(item => item.seed);
            if (index >= 0) queue.splice(index, 1);
            restore();
          } else if (code === 'read_only') {
            setRole(1);
          } else if (code === 'rate_limited' || code === 'busy') {
            // Sent again after a pause; the server applies each operation once.
            setTimeout(() => { for (const item of queue) sendOp(item); }, 1000);
          } else if (['access_revoked', 'session_ended'].includes(code)) {
            closed = true;
            clearTimeout(saveTimer);
            onRole(0);
            members.clear();
            peers();
            report();
            status('revoked', code);
          } else if (queue.length && !['unexpected_hello', 'invalid_awareness'].includes(code)) {
            // The server could not store an operation (it stays queued and goes again after a
            // reconnection): saving failed.
            failed = true;
            report();
          }
          break;
        }
        case 0x87:
          if (awaiting === 'replace') {
            awaiting = null;
            queue.length = 0;
            tell('replace', {bytes: body.length > 2 ? body : seed});
            if (body.length <= 2 && role >= 2) {
              const op = uuidBytes();
              const item = {id: hex(op), op, bytes: seed, seed: true};
              queue.push(item);
              sendOp(item);
            }
          } else if (body.length > 2) tell('remote', {bytes: body});
          scheduleSave();
          report();
          break;
        case 0x88:
          setRole(body[0]);
          break;
      }
    }

    canvas.addEventListener(app + ':collab-opened', event => {
      seed = new Uint8Array(event.detail.seed);
      stateVector = new Uint8Array(event.detail.sv);
      open();
    }, {once: true});
    canvas.addEventListener(app + ':collab-local', event => {
      if (closed) return;
      if (role === 1 || awaiting === 'replace') { restore(); return; }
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
    // Where this user is: sent when it changes, at most every PRESENCE_MS (the latest one wins).
    canvas.addEventListener(app + ':collab-presence', event => {
      presence = String(event.detail?.json || '{}');
      if (presenceTimer) return;
      const wait = Math.max(0, presenceSent + PRESENCE_MS - Date.now());
      presenceTimer = setTimeout(() => { presenceTimer = null; sendPresence(); }, wait);
    });
    canvas.addEventListener(app + ':collab-stopped', () => { closed = true; ws?.close(); report(); status('stopped'); });
    // The file (or a change to it) is too large to share: it is edited and saved alone.
    canvas.addEventListener(app + ':collab-unavailable', () => {
      closed = true; ws?.close(); queue.length = 0; members.clear(); peers(); report(); status('unavailable');
    });
    addEventListener('online', () => { if (!ws && !closed) { retry = 1000; open(); } });
    addEventListener('offline', report);
    return {
      /// Edits not yet stored by the server (closing now would lose them).
      pending: () => queue.length > 0,
      readyToSave: () => synced && role >= 2 && !closed && awaiting !== 'replace' && !queue.length,
      /// The Drive file is being written ('saving'), was written ('saved') or failed ('error').
      file: state => {
        writing = state === 'saving';
        if (writing) needsSave = false;
        else fileFailed = state === 'error';
        scheduleSave();
        report();
      },
    };
  }

  window.SantolvCollab = {connect};
})();
