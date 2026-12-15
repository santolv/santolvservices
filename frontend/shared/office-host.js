// Hosts an ArtCraft editor (WordCraft, GridCraft, DeckCraft, PdfCraft) inside a suite page.
// The editor runs its original WebAssembly build in "page" host mode (data-host="page" on its
// canvas): the host sends `<app>:open` with the file, and the app hands every save to the host as
// `<app>:save` instead of downloading. Files come from and go back to Drive through the Drive API,
// with Drive's revision check, so a save never overwrites a newer version saved elsewhere.
//
// Each editor has the same sharing control and opens the suite's shared permissions dialog.
// Saving is always automatic; the editor shows its
// state beside its own Save button (`<app>:collab-status`), from what the server confirms.
(() => {
  'use strict';
  const API_ORIGIN='';
  const config = window.SantolvOffice;
  const canvas = document.getElementById(config.canvas);
  const status = document.getElementById('office-status');
  const params = new URLSearchParams(location.search);
  const CHUNK = 1024 * 1024;
  const MAX_BYTES = 512 * 1024 * 1024;
  // A document edited alone (too large to share) is saved this long after its last change.
  const ALONE_AUTOSAVE_MS = 2500;
  let me, file = null, dirty = false, saving = Promise.resolve(), collab = null, alone = false, aloneTimer = null;
  let share, fileRole = 0, permissionRequest = 0, switchingDocument = false;
  function setFileRole(role) {
    fileRole = role;
    share.access(role);
    send('collab-share', {});
    if (role < 2) clearTimeout(aloneTimer);
  }
  async function refreshPermissions(refreshDialog = false) {
    const node = file;
    if (!node) return;
    const request = ++permissionRequest;
    try {
      const result = await api('/nodes/' + encodeURIComponent(node.id) + '/share-access');
      if (file?.id !== node.id || request !== permissionRequest) return;
      setFileRole(result.role);
      if (refreshDialog) share.refresh();
      if (alone && result.role === 1) editorStatus('readonly');
    } catch (error) {
      if (file?.id !== node.id || request !== permissionRequest) return;
      setFileRole(0);
      if ([403, 404].includes(error.status)) revokeAccess();
    }
  }
  function revokeAccess() {
    setFileRole(0);
    clearTimeout(aloneTimer);
    canvas.hidden = true;
    canvas.inert = true;
    show(COLLAB_STATUS.revoked[0], 'error');
  }
  // What the page itself says (the saving state is the editor's to show).
  const COLLAB_STATUS = {
    revoked: ['Ya no tienes acceso a este documento.', 'error'],
    unavailable: ['Este archivo es demasiado grande para editarlo a la vez con otras personas: se guarda automáticamente, pero sin ver los cambios de los demás.', 'info']
  };

  function show(text, state = 'info') {
    status.textContent = text;
    status.dataset.state = state;
    status.hidden = !text;
  }
  // The save status beside the editor's Save button.
  function editorStatus(state) {
    canvas.dispatchEvent(new CustomEvent(config.app + ':collab-status', {detail: {state}}));
  }
  async function api(path, {method = 'GET', body, headers = {}} = {}) {
    const h = new Headers(headers);
    if (method !== 'GET') { h.set('X-CSRF-Token', me.csrf_token); h.set('Idempotency-Key', crypto.randomUUID()); }
    if (body !== undefined && !(body instanceof ArrayBuffer) && !ArrayBuffer.isView(body)) { h.set('Content-Type', 'application/json'); body = JSON.stringify(body); }
    const response = await fetch(API_ORIGIN + '/api/v1' + path, {method, body, headers: h, credentials: 'include'});
    if (response.status === 401) { document.body.hidden = true; location.replace('/'); throw new Error('Sesión terminada.'); }
    const data = response.status === 204 ? null : await response.json().catch(() => null);
    if (!response.ok) throw Object.assign(new Error(messageFor(data?.error?.code)), {code: data?.error?.code, status: response.status});
    return data;
  }
  function messageFor(code) {
    return ({
      revision_changed: 'Otra persona ha guardado una versión más reciente. Guarda con otro nombre para no perder tus cambios.',
      revision_conflict: 'Otra persona ha guardado una versión más reciente. Guarda con otro nombre para no perder tus cambios.',
      name_conflict: 'Ya existe un archivo con ese nombre en la carpeta.',
      quota_exceeded: 'No queda espacio en tu Drive.',
      not_found: 'El archivo ya no está disponible o no tienes acceso.',
      service_disabled: 'El servicio está desactivado.',
      service_forbidden: 'No tienes permiso para usar este editor.'
    })[code] || 'No se pudo completar la operación.';
  }
  async function sha256(bytes) {
    return Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256', bytes)), b => b.toString(16).padStart(2, '0')).join('');
  }
  async function download(id) {
    const response = await fetch(API_ORIGIN + '/api/v1/nodes/' + encodeURIComponent(id) + '/content', {credentials: 'include'});
    if (!response.ok) throw new Error(messageFor((await response.json().catch(() => null))?.error?.code));
    const size = Number(response.headers.get('content-length') || 0);
    if (size > MAX_BYTES) throw new Error('El archivo supera el tamaño máximo que admite el editor.');
    return new Uint8Array(await response.arrayBuffer());
  }
  // Drive's resumable upload: create, send checked chunks, complete, wait until stored.
  async function upload(bytes, {name, spaceId, parentId, nodeId, revision}) {
    const created = await api('/uploads', {
      method: 'POST',
      body: {space_id: spaceId, parent_id: parentId ?? null, node_id: nodeId ?? null, name, size: bytes.byteLength, sha256: await sha256(bytes)},
      headers: nodeId ? {'If-Match': '"' + revision + '"'} : {}
    });
    let accepted = false;
    try {
      for (let offset = 0; offset < bytes.byteLength; offset += CHUNK) {
        const chunk = bytes.slice(offset, offset + CHUNK);
        await api('/uploads/' + created.id + '/content', {method: 'PATCH', body: chunk,
          headers: {'Content-Type': 'application/octet-stream', 'Upload-Offset': String(offset), 'X-Chunk-SHA256': await sha256(chunk)}});
      }
      await api('/uploads/' + created.id + '/complete', {method: 'POST'});
      accepted = true;
      for (let attempt = 0; attempt < 240; attempt++) {
        const state = await api('/uploads/' + created.id);
        if (state.state === 'ready') return state.result_node;
        if (state.completion_error) throw new Error(state.completion_error);
        await new Promise(resolve => setTimeout(resolve, 250));
      }
      throw new Error('Drive sigue procesando el archivo. Comprueba la carpeta en unos instantes.');
    } catch (error) {
      if (!accepted) await api('/uploads/' + created.id, {method: 'DELETE'}).catch(() => {});
      throw error;
    }
  }
  async function saveCollaborativeFile() {
    if (fileRole < 2) return;
    try {
      const current = await api('/nodes/' + encodeURIComponent(file.id));
      if (fileRole >= 2 && collab?.readyToSave() && current.id === file.id) {
        file = current;
        send('collab-save', {});
      }
    } catch (error) {
      collab?.file('error');
      show(error.message, 'error');
    }
  }
  async function personalSpace() {
    const {items} = await api('/spaces');
    const space = items.find(item => item.kind === 'personal');
    if (!space) throw new Error('No se encontró tu unidad de Drive.');
    return space.id;
  }
  function send(kind, detail) {
    canvas.dispatchEvent(new CustomEvent(config.app + ':' + kind, {detail}));
  }
  // A save from the editor: the opened file itself (a new Drive version, revision-checked) or a
  // new file beside it (Save As, an export, or an untitled document).
  async function save({name, bytes, saveAs}) {
    if (typeof name !== 'string' || name.length > 255) throw new Error('Nombre de archivo no válido.');
    if (!bytes || typeof bytes.byteLength !== 'number' || bytes.byteLength > MAX_BYTES) {
      throw new Error('El archivo supera el tamaño máximo que admite el editor.');
    }
    const data = new Uint8Array(bytes);
    const replace = file && !saveAs && name === file.name;
    if (replace && (fileRole < 2 || (collab && !collab.readyToSave()))) return;
    // Saving the opened file is automatic: its state is the editor's indicator, and only
    // failures are also explained here.
    const quiet = replace && (collab || alone);
    if (!quiet) show(replace ? 'Guardando…' : 'Guardando «' + name + '» en Drive…', 'pending');
    if (replace) collab ? collab.file('saving') : editorStatus('saving');
    try {
      if (replace) {
        await upload(data, {name, spaceId: file.space_id, parentId: file.parent_id, nodeId: file.id, revision: file.revision});
        file = await api('/nodes/' + encodeURIComponent(file.id));
        if (collab) collab.file('saved');
        else if (alone && dirty) autosaveAlone();
        else editorStatus('saved');
      } else {
        const spaceId = file?.space_id || await personalSpace();
        const nodeId = await upload(data, {name, spaceId, parentId: file?.parent_id ?? null});
        if (saveAs || !file) {
          switchingDocument = true;
          location.replace(location.pathname + '?node=' + encodeURIComponent(nodeId));
          return;
        }
      }
      document.title = (file?.name || name) + ' · Santolv';
      if (!quiet) show('Guardado en Drive', 'saved');
      else if (status.dataset.state === 'error') show('');
    } catch (error) {
      if (replace) collab ? collab.file('error') : editorStatus('error');
      show(error.message, 'error');
    }
  }
  // Edited alone (not shared): saved automatically a moment after the last change.
  function autosaveAlone() {
    clearTimeout(aloneTimer);
    if (!alone || !file || !dirty || fileRole < 2) return;
    editorStatus(navigator.onLine ? 'saving' : 'offline');
    aloneTimer = setTimeout(() => { if (dirty) send('collab-save', {}); }, ALONE_AUTOSAVE_MS);
  }

  // The people editing the document with the user, by person (two tabs of one are one), in the
  // colour the server gave them in this document.
  function people(container, list) {
    const byUser = new Map();
    for (const peer of list) if (peer.user && !byUser.has(peer.user)) byUser.set(peer.user, peer);
    const shown = [...byUser.values()];
    const avatars = shown.slice(0, 4).map(peer => {
      const name = peer.name || 'Otra persona';
      const avatar = document.createElement('span');
      avatar.className = 'office-person';
      avatar.style.setProperty('--person', /^#[0-9a-f]{6}$/i.test(peer.color) ? peer.color : '#1a73e8');
      avatar.textContent = name.split(/\s+/).filter(Boolean).slice(0, 2).map(w => w[0]).join('').toUpperCase() || '?';
      avatar.title = name + ' está editando';
      avatar.setAttribute('role', 'img');
      avatar.setAttribute('aria-label', name + ' está editando');
      return avatar;
    });
    if (shown.length > 4) {
      const more = document.createElement('span');
      more.className = 'office-person';
      more.dataset.more = '';
      more.textContent = '+' + (shown.length - 4);
      more.title = shown.slice(4).map(peer => peer.name).join(', ');
      avatars.push(more);
    }
    container.replaceChildren(...avatars);
  }

  async function start() {
    me = await api('/me');
    window.SantolvShell?.account(me, {logout: async () => { await api('/auth/logout', {method: 'POST'}); window.SantolvShell?.sessionEnded(); location.replace('/'); }, switch: async () => { await api('/auth/logout', {method: 'POST'}); location.replace('/'); }});
    window.SantolvShell?.session(me.expires_at);
    // Presence stays in the global bar. The editor itself opens the sharing dialog.
    const bar = document.createElement('div');
    bar.className = 'office-bar';
    const crowd = document.createElement('div');
    crowd.className = 'office-people';
    crowd.setAttribute('aria-label', 'Personas editando este documento');
    bar.append(crowd);
    document.querySelector('#santolv-topbar .shell-controls')?.prepend(bar);
    share = window.SantolvShare.mount({file: () => file, api});

    const node = params.get('node');
    let bytes = null;
    if (node) {
      show('Abriendo el archivo…', 'pending');
      file = await api('/nodes/' + encodeURIComponent(node));
      if (file.kind !== 'file') throw new Error('Solo se pueden abrir archivos.');
      await refreshPermissions();
      if (!fileRole) throw new Error('No tienes acceso a este documento.');
      bytes = await download(file.id);
      setInterval(() => { if (!canvas.hidden && !document.hidden) refreshPermissions(true); }, 5000);
      document.title = file.name + ' · Santolv';
    }
    canvas.addEventListener(config.app + ':ready', () => {
      if (bytes) { send('open', {name: file.name, bytes}); bytes = null; }
      show('');
    });
    // Real-time collaboration on the opened Drive file (the editor starts it once the file is
    // open: `<app>:collab-opened`).
    if (file && window.SantolvCollab) {
      canvas.addEventListener(config.app + ':collab-opened', () => {
        collab = collabClient;
      }, {once: true});
      const collabClient = window.SantolvCollab.connect({
        app: config.app,
        canvas,
        node: file.id,
        status: state => {
          if (state === 'unavailable') {
            // Not shared after all: it is saved automatically on its own.
            collab = null;
            alone = true;
            editorStatus(dirty ? 'saving' : 'saved');
            autosaveAlone();
          } else if (state === 'revoked') {
            collab = null;
            revokeAccess();
            return;
          } else if (state === 'stopped') {
            collab = null;
            editorStatus('');
          }
          const [text, kind] = COLLAB_STATUS[state] || ['', 'info'];
          if (text) show(text, kind);
        },
        onRole: role => { permissionRequest++; setFileRole(role); share.refresh(); },
        onSave: saveCollaborativeFile,
        onPeers: list => people(crowd, list)
      });
    } else if (file) {
      alone = true;
    }
    canvas.addEventListener(config.app + ':save', event => { saving = saving.then(() => save(event.detail || {})); });
    canvas.addEventListener(config.app + ':dirty', event => {
      dirty = Boolean(event.detail?.dirty);
      if (alone) autosaveAlone();
      else if (dirty && !collab && !file) show('Cambios sin guardar', 'dirty');
    });
    addEventListener('offline', () => { if (alone && dirty) editorStatus('offline'); });
    addEventListener('online', autosaveAlone);
    canvas.addEventListener(config.app + ':failed', event => show('El editor no pudo iniciarse: ' + (event.detail?.error || 'error desconocido'), 'error'));
    // Collaborating, what the server stored is safe; only edits it has not confirmed would be lost.
    addEventListener('beforeunload', event => {
      if (!switchingDocument && (collab ? collab.pending() : dirty)) { event.preventDefault(); event.returnValue = ''; }
    });
    show('Cargando el editor…', 'pending');
    const module = await import(config.module);
    await module.default({module_or_path: config.wasm});
  }
  start().catch(error => show(error.message || 'No se pudo abrir el editor.', 'error'));
})();
