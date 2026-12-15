(() => {
  'use strict';
  const M = globalThis.NotesMarkdown;
  const {api, start} = window.SantolvRecords.create();
  const $ = id => document.getElementById(id);
  const svgPaths = {
    plus:'M12 5v14m-7-7h14', search:'M20 20l-4-4m2-5a7 7 0 1 1-14 0 7 7 0 0 1 14 0Z',
    document:'M14 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9Zm0 0v6h6M8 13h8m-8 4h6',
    chevron:'m9 6 6 6-6 6', more:'M5 12h.01M12 12h.01M19 12h.01', grip:'M9 5h.01m6 0h.01M9 12h.01m6 0h.01M9 19h.01m6 0h.01',
    undo:'m9 5-5 5 5 5m-5-5h10a5 5 0 0 1 0 10h-3',
    redo:'m15 5 5 5-5 5m5-5H10a5 5 0 0 0 0 10h3',
    link:'m10 13 4-4m-5 7-2 2a4 4 0 0 1-6-6l4-4a4 4 0 0 1 6 0m2 8a4 4 0 0 0 6 0l4-4a4 4 0 0 0-6-6l-2 2',
  };
  function element(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  }
  function icon(name) {
    const svg = document.createElementNS('http://www.w3.org/2000/svg','svg');
    const path = document.createElementNS(svg.namespaceURI,'path');
    svg.setAttribute('viewBox','0 0 24 24');
    svg.setAttribute('aria-hidden','true');
    path.setAttribute('d',svgPaths[name]);
    if (['more','grip'].includes(name)) path.setAttribute('stroke-width','3');
    svg.append(path);
    return svg;
  }
  function button(label, name, className = '') {
    const node = element('button', className, name ? undefined : label);
    node.type = 'button';
    if (name) {
      node.classList.add('notes-icon');
      node.title = label;
      node.setAttribute('aria-label',label);
      node.append(icon(name));
    }
    return node;
  }
  for (const node of document.querySelectorAll('.notes-app [data-icon]')) node.append(icon(node.dataset.icon));

  const errorText = error => ({
    note_cycle:'Una página no puede moverse dentro de sí misma ni de una subpágina.',
    invalid_note_image:'La imagen debe ser PNG, JPEG, GIF o WebP y tener como máximo 32 megapíxeles.',
    note_images_full:'Esta página ha alcanzado su límite de 32 MB de imágenes.',
    note_conflict:'Otra pestaña cambió esta nota. Exporta tu borrador antes de recargar.',
    payload_too_large:'El archivo supera el tamaño permitido.',
  })[error.code] || error.message;
  const noteUrl = id => '/notion/?id=' + encodeURIComponent(id);
  const blankBlock = () => ({type:'text',raw:'',after:''});
  const ui = {notes:new Map(), results:[], expanded:new Set(), cursor:null, archived:false};
  let note, active, timer, listRequest, searchTimer, navigation = 0, ready = false;
  let draggedBlock, draggedPage, command, imageTarget, dialogAction, importing = false, createKey = null;

  function libraryError(error) {
    $('library-error').textContent = error ? errorText(error) : '';
    $('library-error').hidden = !error;
  }
  function setStatus(text, error = false) {
    $('save-state').textContent = text;
    $('save-state').dataset.error = String(error);
  }
  function cleanTitle(value) { return value.trim() || 'Sin título'; }
  function content(state) { return M.serialize(state.leading, state.blocks); }
  function makeState(data) {
    const {leading,blocks} = M.parse(data.content);
    return { data, leading, blocks:blocks.length ? blocks : [blankBlock()], title:data.title,
      past:[], future:[], dirty:false, edit:null, closedToggles:new Map(), visible:200 };
  }
  function dirty() {
    note.dirty = true;
    clearTimeout(timer);
    setStatus('Cambios pendientes');
    const state = note;
    timer = setTimeout(() => void flush(state), 650);
  }
  function syncMetadata(data) {
    const {content: ignored, ...metadata} = data;
    if (ui.notes.has(data.id)) ui.notes.set(data.id,metadata);
    ui.results = ui.results.map(item => item.id === data.id ? metadata : item);
    renderTree();
    renderCrumbs();
  }
  async function flush(state = note) {
    if (!state) return true;
    for (;;) {
      if (state.saving) {
        if (!await state.saving) return false;
        continue;
      }
      if (!state.dirty) return true;
      if (state === note) {
        clearTimeout(timer);
        setStatus('Guardando…');
        $('retry').hidden = true;
      }
      const body = {title:cleanTitle(state.title), content:content(state), archived:state.data.archived_at !== null, revision:state.data.updated_at};
      state.dirty = false;
      state.saving = (async () => {
        try {
          const saved = await api('/notion/' + state.data.id,{method:'PUT',body});
          state.data = saved;
          if (state === note) {
            syncMetadata(saved);
            setStatus(state.dirty ? 'Cambios pendientes' : 'Guardado');
          }
          return true;
        } catch (error) {
          state.dirty = true;
          if (state === note) {
            setStatus(errorText(error),true);
            $('retry').hidden = error.code === 'note_conflict';
          }
          return false;
        } finally { state.saving = null; }
      })();
      if (!await state.saving) return false;
    }
  }
  window.addEventListener('beforeunload', event => {
    if (note?.dirty || note?.saving || importing) { event.preventDefault(); event.returnValue = ''; }
  });
  document.addEventListener('visibilitychange', () => {
    if (document.hidden && note?.dirty) void flush();
  });
  $('retry').addEventListener('click', () => void flush());

  function renderCrumbs() {
    const crumbs = $('crumbs');
    crumbs.replaceChildren();
    if (!note) return;
    let parent = note.data.parent_id;
    const path = [], seen = new Set([note.data.id]);
    while (parent && ui.notes.has(parent) && !seen.has(parent)) {
      seen.add(parent);
      const page = ui.notes.get(parent); path.unshift(page); parent = page.parent_id;
    }
    for (const page of path.slice(-4)) {
      const link = button(page.title); link.addEventListener('click', () => void open(page.id));
      crumbs.append(link, element('span', '', '›'));
    }
    crumbs.append(element('strong','',cleanTitle(note.title)));
  }
  function renderTree() {
    const tree = $('tree');
    const searching = !!$('search').value.trim();
    const items = ui.results.map(item => ui.notes.get(item.id) || item);
    const visible = new Set(items.map(item => item.id));
    const groups = new Map();
    for (const item of items) {
      const parent = !searching && visible.has(item.parent_id) ? item.parent_id : null;
      if (!groups.has(parent)) groups.set(parent, []);
      groups.get(parent).push(item);
    }
    function branch(parent, level) {
      const list = element('ul');
      for (const item of groups.get(parent) || []) {
        const li = element('li'), row = element('div','notes-tree-row');
        const arrow = button('Mostrar subpáginas','chevron');
        const openBranch = ui.expanded.has(item.id);
        arrow.disabled = !groups.has(item.id) || level >= 24;
        arrow.setAttribute('aria-expanded',String(openBranch));
        arrow.title = openBranch ? 'Ocultar subpáginas' : 'Mostrar subpáginas';
        arrow.setAttribute('aria-label',arrow.title);
        arrow.addEventListener('click', () => {
          if (openBranch) ui.expanded.delete(item.id); else ui.expanded.add(item.id);
          renderTree();
          tree.querySelector('[data-note-row="'+item.id+'"]')?.firstElementChild.focus();
        });
        const link = button(item.title, null, 'notes-tree-link');
        link.replaceChildren(icon('document'),element('span','',item.title));
        link.title = item.title;
        if (item.id === note?.data.id) link.setAttribute('aria-current','page');
        link.addEventListener('click', () => void open(item.id));
        link.draggable = !ui.archived && !searching;
        link.addEventListener('dragstart', event => {
          draggedPage = item.id; event.dataTransfer.effectAllowed = 'move'; event.dataTransfer.setData('text/plain',item.title);
        });
        link.addEventListener('dragend', () => { draggedPage = null; row.classList.remove('notes-drop-page'); });
        row.dataset.noteRow = item.id;
        row.addEventListener('dragover', event => {
          if (!draggedPage || draggedPage === item.id) return;
          event.preventDefault(); event.dataTransfer.dropEffect = 'move'; row.classList.add('notes-drop-page');
        });
        row.addEventListener('dragleave', event => {
          if (!row.contains(event.relatedTarget)) row.classList.remove('notes-drop-page');
        });
        row.addEventListener('drop', event => {
          if (!draggedPage) return;
          event.preventDefault(); row.classList.remove('notes-drop-page');
          const id = draggedPage; draggedPage = null;
          if (id !== item.id) void movePage(id,item.id).catch(libraryError);
        });
        row.append(arrow,link); li.append(row);
        if (openBranch && !arrow.disabled) li.append(branch(item.id,level+1));
        list.append(li);
      }
      return list;
    }
    tree.replaceChildren(items.length ? branch(null,0) : element('p','notes-empty',searching ? 'Sin resultados' : ui.archived ? 'No hay páginas archivadas' : 'Todavía no hay páginas'));
  }
  async function load(append = false) {
    if (append && !ui.cursor) return;
    listRequest?.abort();
    const request = new AbortController();
    listRequest = request;
    const query = new URLSearchParams({summary:'true',archived:String(ui.archived),limit:'100'});
    const search = $('search').value.trim();
    if (search) query.set('q',search);
    if (append) query.set('cursor',ui.cursor);
    $('tree').setAttribute('aria-busy','true');
    $('more').disabled = true;
    libraryError();
    try {
      const data = await api('/notion?' + query,{signal:request.signal});
      if (request !== listRequest) return;
      ui.cursor = data.next_cursor;
      if (!append) ui.results = [];
      for (const item of data.items) ui.notes.set(item.id,item);
      ui.results.push(...data.items);
      $('more').hidden = !ui.cursor;
      renderTree();
    } catch (error) {
      if (request === listRequest && error.name !== 'AbortError') libraryError(error);
    } finally {
      if (request === listRequest) {
        $('tree').setAttribute('aria-busy','false');
        $('more').disabled = false;
      }
    }
  }
  async function choices(archived = false) {
    const query = new URLSearchParams({summary:'true',archived:String(archived),limit:'100'});
    const all = [];
    for (;;) {
      const {items,next_cursor} = await api('/notion?' + query);
      all.push(...items);
      if (!next_cursor) return all;
      query.set('cursor',next_cursor);
    }
  }
  async function open(id, options = {}) {
    if (!ready || importing && !options.imported) return;
    if (id && note?.data.id === id) return;
    const request = ++navigation;
    if (!await flush() || request !== navigation) return;
    libraryError();
    try {
      const page = options.data ?? (id ? await api('/notion/' + encodeURIComponent(id)) : null);
      if (request !== navigation) return;
      // Edits made while the requested page was loading still belong to the old page.
      if (!await flush() || request !== navigation) return;
      closeCommand();
      closeBlockMenus();
      active = null;
      note = page ? makeState(page) : null;
      $('document').hidden = !note;
      $('blank').hidden = Boolean(note);
      $('page-actions').hidden = !note;
      $('retry').hidden = true;
      setStatus(note ? 'Guardado' : '');
      setPageMenu(false);
      if (note) {
        $('title').value = note.title === 'Sin título' ? '' : note.title;
        $('archive-page').textContent = page.archived_at ? 'Restaurar' : 'Archivar';
        $('source-tasks').hidden = !page.source_note_id;
        let parent = page.parent_id;
        while (parent && !ui.expanded.has(parent)) {
          ui.expanded.add(parent); parent = ui.notes.get(parent)?.parent_id;
        }
        window.scrollTo(0,0);
        $('scroll').scrollTop = 0;
        renderBlocks();
      } else $('blocks').replaceChildren();
      renderTree(); renderCrumbs();
      if (!options.history && (id || location.search)) history.pushState(null,'',id ? noteUrl(id) : '/notion/');
      if (options.focus) { $('title').focus(); $('title').select(); }
      if (matchMedia('(max-width: 620px)').matches) $('document').closest('.notes-app').classList.remove('mobile-sidebar');
    } catch (error) {
      if (request === navigation) libraryError(error);
    }
  }
  async function createPage(body) {
    if (!createKey) createKey = crypto.randomUUID();
    const response = await fetch('/api/v1/notion',{method:'POST',credentials:'same-origin',
      headers:{'Content-Type':'application/json','X-CSRF-Token':session.csrf_token,'Idempotency-Key':createKey},
      body:JSON.stringify(body)});
    const data = await response.json().catch(() => null);
    if (!response.ok) throw Object.assign(new Error(data?.error?.code || 'No se pudo completar la operación.'),{status:response.status,code:data?.error?.code});
    createKey = null;
    return data;
  }
  async function create(parent = null, title = 'Sin título', markdown = '') {
    if (!ready || importing || !await flush()) return;
    try {
      const page = await createPage({title,content:markdown,parent_id:parent});
      if (parent) ui.expanded.add(parent);
      ui.archived = false;
      $('search').value = '';
      refreshSegment();
      await load();
      await open(page.id,{data:page,focus:true});
    } catch (error) { libraryError(error); }
  }
  async function movePage(id, parent_id) {
    const known = note?.data.id === id ? note.data : ui.notes.get(id);
    const revision = known?.updated_at || (await api('/notion/' + id)).updated_at;
    await api('/notion/' + id + '/parent',{method:'PUT',body:{parent_id,revision}});
    if (parent_id) ui.expanded.add(parent_id);
    if (note?.data.id === id) {
      note.data = await api('/notion/' + id);
      syncMetadata(note.data);
    }
    await load();
    renderCrumbs();
  }
  function refreshSegment() {
    for (const control of document.querySelectorAll('.notes-app [data-archive]')) {
      control.setAttribute('aria-pressed',String(control.dataset.archive === String(ui.archived)));
    }
  }
  $('search').addEventListener('input', () => {
    clearTimeout(searchTimer);
    listRequest?.abort();
    searchTimer = setTimeout(() => void load(),220);
  });
  for (const control of document.querySelectorAll('.notes-app [data-archive]')) control.addEventListener('click', () => {
    ui.archived = control.dataset.archive === 'true'; refreshSegment(); void load();
  });
  $('new').addEventListener('click', () => void create());
  $('new-empty').addEventListener('click', () => void create());
  $('more').addEventListener('click', () => void load(true));
  window.addEventListener('popstate', () => void open(new URLSearchParams(location.search).get('id'),{history:true}));

  function snapshot() {
    return {title:note.title, blocks:note.blocks.map(block => ({...block})), index:active?.index ?? null,
      selection:active ? [active.input.selectionStart,active.input.selectionEnd] : null};
  }
  function historyButtons() {
    $('undo').disabled = !note.past.length;
    $('redo').disabled = !note.future.length;
  }
  function remember(group = null) {
    const now = performance.now();
    if (!group || note.edit?.group !== group || now - note.edit.at > 650) {
      note.past.push(snapshot());
      const limit = Math.max(4,Math.min(60,Math.floor(18_000 / note.blocks.length)));
      if (note.past.length > limit) note.past.splice(0,note.past.length - limit);
    }
    note.edit = group ? {group,at:now} : null;
    note.future = []; historyButtons();
  }
  function undo(redo = false) {
    if (!note) return;
    const previous = (redo ? note.future : note.past).pop();
    if (!previous) return;
    (redo ? note.past : note.future).push(snapshot());
    note.edit = null;
    note.blocks = previous.blocks;
    note.title = previous.title;
    note.closedToggles.clear();
    $('title').value = previous.title === 'Sin título' ? '' : previous.title;
    renderBlocks(previous.index, previous.selection);
    renderCrumbs(); dirty();
  }
  $('title').addEventListener('beforeinput', () => { if (note) remember('title'); });
  $('title').addEventListener('input', () => { if (note) { note.title = $('title').value; renderCrumbs(); dirty(); } });
  for (const id of ['undo','redo']) $(id).addEventListener('click', () => undo(id === 'redo'));
  $('title').addEventListener('keydown', event => {
    if (event.key === 'Enter') { event.preventDefault(); activate(0); }
  });

  function preview(block, target, nested = false) {
    const value = M.field(block).value;
    if (block.type === 'image') {
      const {alt,url} = M.imageParts(block.raw);
      const privateUrl = M.imageUrl(url);
      if (privateUrl) {
        const figure = element('figure'), image = element('img');
        image.src = privateUrl; image.alt = alt; image.loading = 'lazy'; image.decoding = 'async';
        image.addEventListener('error', () => figure.replaceChildren(element('figcaption','','Imagen no disponible')));
        figure.append(image);
        if (alt) figure.append(element('figcaption','',alt));
        target.append(figure);
      } else if (!url && !nested) {
        const add = button('Seleccionar imagen',null,'notes-placeholder-button');
        add.addEventListener('click', () => chooseImage(block));
        target.append(add);
      } else if (url) {
        const safe = M.destination(url);
        if (!safe) { target.append(alt || 'Imagen sin enlace válido'); return; }
        const link = element('a','',alt || 'Abrir imagen externa'); link.href = safe; link.target = '_blank'; link.rel = 'noopener noreferrer';
        target.append(link);
      }
    } else if (block.type === 'table') {
      const [heading, , ...body] = block.raw.split(/\r?\n/);
      const table = element('table'), thead = table.createTHead(), tbody = table.createTBody();
      for (const [text,row,tag] of [[heading,thead.insertRow(),'th'],...body.map(line => [line,tbody.insertRow(),'td'])]) {
        for (const cell of M.cells(text)) {
          const node = element(tag); M.inline(cell,node); row.append(node);
        }
      }
      target.append(table);
    } else if (block.type === 'toggle' && !nested) {
      const detail = element('details'), lines = block.raw.split(/\r?\n/);
      const summary = element('summary');
      M.inline(lines[1]?.match(/^<summary>(.*)<\/summary>$/)?.[1] || 'Desplegable',summary);
      detail.open = note.closedToggles.get(block) === false || (note.closedToggles.get(block) === undefined && /^<details open>/.test(block.raw));
      detail.addEventListener('toggle', () => { if (note?.blocks.includes(block)) note.closedToggles.set(block,!detail.open); });
      detail.append(summary);
      for (const child of M.parse(lines.slice(2,-1).join('\n')).blocks) {
        const body = element('div','notes-view'); preview(child,body,true); detail.append(body);
      }
      target.append(detail);
    } else if (block.type === 'code') {
      const lines = block.raw.split(/\r?\n/);
      target.textContent = lines.slice(1, /^ {0,3}(`{3,}|~{3,})\s*$/.test(lines.at(-1)) ? -1 : undefined).join('\n');
    } else {
      M.inline(block.type === 'quote' ? value.replace(/^[ \t]*> ?/gm,'') : value,target);
    }
  }
  function showPreview(index) {
    const block = note.blocks[index];
    const main = $('blocks').children[index]?.querySelector('.notes-block-main');
    if (!main) return;
    const view = element('div','notes-view');
    view.tabIndex = 0; view.dataset.placeholder = 'Escribe o pulsa / para añadir un bloque';
    view.setAttribute('aria-label','Editar ' + (M.kinds.find(kind => kind[0] === block.type)?.[2] || 'bloque').toLowerCase());
    preview(block,view);
    view.addEventListener('click', event => {
      const link = event.target.closest('a');
      if (link && M.notePath.test(link.getAttribute('href'))) {
        if (!event.ctrlKey && !event.metaKey && !event.shiftKey) {
          event.preventDefault(); void open(new URL(link.href).searchParams.get('id'));
        }
      } else if (!event.target.closest('a,summary,button')) activate(index);
    });
    view.addEventListener('keydown', event => {
      if (event.target === view && (event.key === 'Enter' || event.key === 'F2')) {
        event.preventDefault(); activate(index);
      }
    });
    main.replaceChildren(view);
  }
  function editableValue(block) {
    if (['table','toggle','image','code'].includes(block.type)) return {marker:'',value:block.raw};
    return M.field(block);
  }
  function activate(index, selection = null) {
    if (!note?.blocks[index]) return;
    if (active?.index === index) { active.input.focus(); return active.input; }
    leaveActive();
    const block = note.blocks[index];
    const input = element('textarea','notes-edit');
    const {marker,value} = editableValue(block);
    input.rows = 1;
    input.value = value;
    input.spellcheck = block.type !== 'code';
    input.placeholder = 'Escribe o pulsa /';
    input.setAttribute('aria-label','Contenido del bloque ' + (index + 1));
    const row = $('blocks').children[index];
    active = {index,input,marker};
    row.querySelector('.notes-block-main').replaceChildren(input);
    input.addEventListener('beforeinput', () => remember(block));
    input.addEventListener('input', () => {
      block.raw = active.marker + input.value;
      dirty(); updateCommand();
    });
    input.addEventListener('keydown', event => blockKey(event,block));
    input.addEventListener('blur', () => {
      queueMicrotask(() => {
        if (active?.input === input && !row.contains(document.activeElement) &&
            !document.activeElement?.closest('.notes-format,.notes-dialog')) leaveActive();
      });
    });
    input.focus({preventScroll:true});
    input.setSelectionRange(...(selection || [value.length,value.length]));
    return input;
  }
  function leaveActive() {
    if (!active) return;
    const {index} = active;
    active = null;
    closeCommand();
    if (note?.blocks[index]) showPreview(index);
  }
  function renderBlocks(focus = null, selection = null) {
    active = null; closeCommand(); closeBlockMenus();
    const list = $('blocks');
    list.replaceChildren();
    if (focus !== null) note.visible = Math.max(note.visible,focus+1);
    const extra = note.blocks.length > note.visible;
    $('more-blocks').hidden = !extra;
    $('add-block').hidden = extra;
    note.blocks.slice(0,note.visible).forEach((block,index) => {
      const row = element('div','notes-block');
      row.dataset.kind = block.type;
      const add = button('Insertar bloque debajo','plus'), grip = button('Acciones del bloque; arrastra para mover','grip','notes-grip');
      const body = element('div','notes-block-body'), main = element('div','notes-block-main');
      add.addEventListener('click', () => insert(index+1,true));
      grip.setAttribute('aria-expanded','false');
      grip.addEventListener('click', () => openBlockMenu(row,grip,index));
      grip.draggable = true;
      grip.addEventListener('dragstart', event => {
        draggedBlock = block;
        event.dataTransfer.effectAllowed = 'move'; event.dataTransfer.setData('text/plain',block.raw);
      });
      grip.addEventListener('dragend', () => { draggedBlock = null; clearDrop(); });
      row.addEventListener('dragover', event => {
        if (!draggedBlock || draggedBlock === block) return;
        event.preventDefault(); event.dataTransfer.dropEffect = 'move'; clearDrop();
        row.dataset.drop = event.clientY < row.getBoundingClientRect().top + row.offsetHeight / 2 ? 'before' : 'after';
      });
      row.addEventListener('dragleave', event => { if (!row.contains(event.relatedTarget)) delete row.dataset.drop; });
      row.addEventListener('drop', event => {
        if (!draggedBlock || draggedBlock === block) return;
        event.preventDefault();
        const from = note.blocks.indexOf(draggedBlock), to = index + (row.dataset.drop === 'after' ? 1 : 0);
        draggedBlock = null; clearDrop(); moveBlock(from,to);
      });
      if (block.type === 'task') {
        const box = element('input','notes-task-box'); box.type = 'checkbox';
        box.checked = /^[ \t]*[-*+] \[[xX]\]/.test(block.raw); box.setAttribute('aria-label','Marcar tarea del bloque ' + (index + 1));
        box.addEventListener('change', () => {
          remember(); block.raw = block.raw.replace(/^([ \t]*[-*+] \[)[ xX](\])/,(_,before,after) => before + (box.checked ? 'x' : ' ') + after);
          if (active?.index === index) active.marker = M.field(block).marker;
          dirty();
        });
        body.append(box);
      } else if (['bullets','ordered'].includes(block.type)) {
        const bullet = element('span','notes-bullet',block.type === 'bullets' ? '•' : M.field(block).marker.trim());
        bullet.setAttribute('aria-hidden','true'); body.append(bullet);
      }
      body.append(main); row.append(add,grip,body); list.append(row); showPreview(index);
    });
    historyButtons();
    if (focus !== null && note.blocks[focus]) {
      activate(focus,selection);
      list.children[focus].scrollIntoView({block:'nearest'});
    }
  }
  function clearDrop() { for (const row of $('blocks').querySelectorAll('[data-drop]')) delete row.dataset.drop; }
  function isolateParagraphs() {
    for (let i = 0; i < note.blocks.length - 1; i++) {
      const block = note.blocks[i];
      if (block.type === note.blocks[i+1].type && ['text','quote'].includes(block.type) && !/\n[ \t\r]*\n/.test(block.after)) block.after = '\n\n';
    }
  }
  function insert(index,palette = false) {
    remember();
    note.blocks.splice(index,0,blankBlock());
    isolateParagraphs();
    renderBlocks(index);
    if (palette) openCommand(index,'',null);
    dirty();
  }
  function moveBlock(from, before) {
    const to = before - (from < before ? 1 : 0);
    if (from < 0 || to === from) return;
    remember();
    note.blocks.splice(to,0,...note.blocks.splice(from,1));
    isolateParagraphs();
    renderBlocks(to); dirty();
  }
  function closeBlockMenus() {
    for (const menu of $('blocks').querySelectorAll('.notes-block-menu')) {
      menu.previousElementSibling?.setAttribute('aria-expanded','false'); menu.remove();
    }
  }
  function openBlockMenu(row,grip,index) {
    const wasOpen = grip.getAttribute('aria-expanded') === 'true';
    closeBlockMenus();
    if (wasOpen) return;
    const menu = element('div','notes-popover notes-block-menu');
    const actions = [
      ['Insertar debajo', () => insert(index+1,true)],
      ['Cambiar tipo de bloque…', () => {
        const input = activate(index); openCommand(index,'',null); input.focus();
      }],
      ['Duplicar bloque', () => {
        remember(); note.blocks.splice(index+1,0,{...note.blocks[index]}); isolateParagraphs(); renderBlocks(index+1); dirty();
      }],
      ['Mover arriba', () => moveBlock(index,index-1), index === 0],
      ['Mover abajo', () => moveBlock(index,index+2), index === note.blocks.length-1],
      ['Eliminar bloque', () => removeBlock(index)],
    ];
    if (note.blocks[index].type === 'image') actions.splice(2,0,['Reemplazar imagen', () => chooseImage(note.blocks[index])]);
    for (const [label,run,disabled] of actions) {
      const control = button(label); control.disabled = Boolean(disabled);
      control.addEventListener('click', () => { closeBlockMenus(); run(); });
      menu.append(control);
    }
    grip.setAttribute('aria-expanded','true');
    grip.after(menu);
    menu.querySelector('button').focus();
  }
  function removeBlock(index) {
    remember();
    const [removed] = note.blocks.splice(index,1);
    note.closedToggles.delete(removed);
    if (!note.blocks.length) note.blocks.push(blankBlock());
    renderBlocks(Math.max(0,index-1)); dirty();
  }
  $('add-block').addEventListener('click', () => insert(note.blocks.length,true));
  $('more-blocks').addEventListener('click', () => {
    const first = note.visible;
    note.visible += 200;
    renderBlocks();
    $('blocks').children[first]?.querySelector('.notes-view').focus();
  });
function normalize(value) {
    return value.normalize('NFD').replace(/[\u0300-\u036f]/g,'').toLowerCase();
  }
  function closeCommand() { command?.menu.remove(); command = null; }
  function updateCommand() {
    if (!active) return;
    const value = active.input.value;
    const match = value.match(/^\/([-\p{L}\p{N} ]{0,40})$/u);
    if (match) openCommand(active.index,match[1],value);
    else closeCommand();
  }
  function openCommand(index,filter,typed) {
    closeCommand(); closeBlockMenus();
    const menu = element('div','notes-popover notes-command');
    menu.setAttribute('role','listbox'); menu.setAttribute('aria-label','Tipos de bloque');
    const kinds = M.kinds.filter(kind => normalize(kind[2] + ' ' + kind[0]).includes(normalize(filter)));
    const controls = kinds.map(([type,symbol,label]) => {
      const control = button(label);
      control.replaceChildren(element('span','',symbol),element('span','',label));
      control.setAttribute('role','option'); control.tabIndex = -1;
      control.addEventListener('pointerdown', event => event.preventDefault());
      control.addEventListener('click', () => selectKind(index,type,typed));
      menu.append(control);
      return control;
    });
    if (!controls.length) menu.append(element('span','notes-empty','Sin comandos'));
    $('blocks').children[index].append(menu);
    command = {menu,controls,index,selected:0,typed};
    controls[0]?.setAttribute('aria-selected','true');
  }
  function moveCommand(direction) {
    const {controls} = command;
    if (!controls.length) return;
    controls[command.selected].setAttribute('aria-selected','false');
    command.selected = (command.selected + direction + controls.length) % controls.length;
    const selected = controls[command.selected];
    selected.setAttribute('aria-selected','true');
    selected.scrollIntoView({block:'nearest'});
  }
  function selectKind(index,type,typed) {
    const current = note.blocks[index];
    const value = typed === null ? M.field(current).value : '';
    closeCommand();
    if (type === 'link') {
      if (typed !== null) {
        remember(); current.raw = M.field(current).marker; renderBlocks(index); dirty();
      }
      void formatBlock('link'); return;
    }
    remember();
    const template = M.kinds.find(kind => kind[0] === type)[3];
    let raw = template + value, caret = value.length;
    if (type === 'code') { raw = '```\n' + value + '\n```'; caret += 4; }
    else if (type === 'toggle') { raw = template.replace('Título',value || 'Título'); caret = 19; }
    else if (type === 'table' || type === 'image') { raw = template; caret = 2; }
    const changed = {type,raw,after:current.after};
    note.blocks[index] = changed;
    renderBlocks(index,[caret,caret]);
    dirty();
    if (type === 'image') chooseImage(changed);
  }
  function blockKey(event,block) {
    if (event.isComposing) return;
    const {index,input,marker} = active;
    if (command && ['ArrowDown','ArrowUp','Enter','Escape'].includes(event.key)) {
      event.preventDefault();
      if (event.key === 'Escape') closeCommand();
      else if (event.key === 'Enter') command.controls[command.selected]?.click();
      else moveCommand(event.key === 'ArrowDown' ? 1 : -1);
      return;
    }
    if (event.altKey && event.shiftKey && ['ArrowUp','ArrowDown'].includes(event.key)) {
      event.preventDefault();
      const direction = event.key === 'ArrowUp' ? -1 : 1;
      if (note.blocks[index + direction]) moveBlock(index,index + (direction === 1 ? 2 : -1));
    } else if (event.key === 'Enter' && !event.shiftKey && !event.ctrlKey && !event.metaKey &&
               !['code','toggle','table','image'].includes(block.type)) {
      event.preventDefault();
      remember();
      const rest = input.value.slice(input.selectionEnd);
      const before = input.value.slice(0,input.selectionStart);
      const next = ['ordered','bullets','task'].includes(block.type) && before ?
        {type:block.type,raw:(block.type === 'ordered' ? (Number(marker.match(/\d+/)?.[0] || 0) + 1) + '. ' : block.type === 'task' ? '- [ ] ' : '- ') + rest,after:block.after} :
        {...blankBlock(),raw:rest,after:block.after};
      block.raw = before || next.type !== 'text' ? marker + before : '';
      if (!block.raw) block.type = 'text';
      block.after = ['ordered','bullets','task'].includes(next.type) ? '\n' : '\n\n';
      note.blocks.splice(index+1,0,next);
      renderBlocks(index+1,[0,0]); dirty();
    } else if (event.key === 'Backspace' && !input.value && note.blocks.length > 1) {
      event.preventDefault(); removeBlock(index);
    } else if (event.key === 'Escape') {
      leaveActive();
      $('blocks').children[index]?.querySelector('.notes-view').focus();
    }
  }
  async function formatBlock(action) {
    if (!note) return;
    const input = active?.input || activate(0);
    const block = note.blocks[active.index];
    const {selectionStart:start,selectionEnd:end} = input;
    if (action === 'link') {
      const state = note;
      try {
        const available = (await choices()).filter(page => page.id !== state.data.id);
        if (state !== note) return;
        if (!available.length) { setStatus('Crea otra página para poder enlazarla.',true); return; }
        showChoice('Enlazar una nota','Insertar enlace',available,async id => {
          if (note !== state || !state.blocks.includes(block)) return;
          const label = input.value.slice(start,end) || available.find(page => page.id === id).title;
          replaceSelection(block,start,end,M.markdownLink(label,noteUrl(id)));
        });
      } catch (error) { setStatus(errorText(error),true); }
      return;
    }
    const [left,right] = {bold:['**','**'],italic:['*','*'],underline:['<u>','</u>'],strike:['~~','~~']}[action];
    replaceSelection(block,...M.formatSelection(input.value,start,end,left,right));
  }
  function replaceSelection(block,start,end,replacement,selection = null) {
    const index = note.blocks.indexOf(block);
    if (index === -1) return;
    const input = activate(index);
    remember();
    input.setRangeText(replacement,start,end,'end');
    if (selection) input.setSelectionRange(start+selection[0],start+selection[1]);
    block.raw = active.marker + input.value;
    dirty(); updateCommand();
  }
  for (const control of document.querySelectorAll('.notes-format button')) {
    control.addEventListener('pointerdown', event => event.preventDefault());
    if (control.dataset.format) control.addEventListener('click', () => void formatBlock(control.dataset.format));
  }
  document.addEventListener('keydown', event => {
    if (event.isComposing || event.defaultPrevented || document.querySelector('.notes-dialog[open]')) return;
    if (event.key === 'Escape') { closeBlockMenus(); setPageMenu(false); return; }
    if (!(event.ctrlKey || event.metaKey) || event.altKey) return;
    const key = event.key.toLowerCase();
    if (key === 's' && note) { event.preventDefault(); void flush(); }
    else if (key === 'f' && event.shiftKey) { event.preventDefault(); $('search').focus(); }
    else if (note && ['z','y'].includes(key) && event.target !== $('search')) {
      event.preventDefault(); undo(key === 'y' || event.shiftKey);
    } else if (note && event.target !== $('title') && event.target !== $('search')) {
      const format = {b:'bold',i:'italic',u:'underline',k:'link',...(event.shiftKey ? {x:'strike'} : {})}[key];
      if (format) { event.preventDefault(); void formatBlock(format); }
    }
  });

  function showChoice(title,action,items,run,root = false) {
    $('choose-title').textContent = title;
    $('choose-ok').textContent = action;
    $('choose-error').hidden = true;
    const select = $('choose-select');
    select.replaceChildren();
    if (root) select.add(new Option('Nivel principal','root'));
    for (const item of items) select.add(new Option(item.title,item.id));
    dialogAction = run;
    $('choose').showModal();
    select.focus();
  }
  $('choose-cancel').addEventListener('click', () => $('choose').close());
  $('choose-form').addEventListener('submit', async event => {
    event.preventDefault();
    const ok = $('choose-ok');
    ok.disabled = true;
    try {
      const value = $('choose-select').value;
      await dialogAction(value === 'root' ? null : value);
      $('choose').close();
    } catch (error) {
      $('choose-error').textContent = errorText(error);
      $('choose-error').hidden = false;
    } finally { ok.disabled = false; }
  });
  function setPageMenu(open) {
    $('page-menu').hidden = !open;
    $('page-more').setAttribute('aria-expanded',String(open));
  }
  $('page-more').addEventListener('click', () => setPageMenu($('page-menu').hidden));
  document.addEventListener('click', event => {
    if (!event.target.closest('.notes-page-action')) setPageMenu(false);
    if (!event.target.closest('.notes-block')) closeBlockMenus();
  });
  for (const control of document.querySelectorAll('#page-menu button')) control.addEventListener('click', async () => {
    setPageMenu(false);
    const state = note, id = state.data.id;
    try {
      switch (control.dataset.pageAction) {
        case 'child': await create(id); break;
        case 'move': {
          const options = await choices();
          if (note === state) showChoice('Mover página','Mover',options.filter(page => page.id !== id),parent => movePage(id,parent),true);
          break;
        }
        case 'copy': await navigator.clipboard.writeText(new URL(noteUrl(id),location.origin).href); setStatus('Enlace copiado'); break;
        case 'export': await exportMarkdown(state); break;
        case 'tasks':
          if (state.data.source_note_id && await flush()) location.assign('/tasks/?note=' + encodeURIComponent(state.data.source_note_id));
          break;
        case 'archive': {
          if (!await flush(state) || note !== state) break;
          const updated = await api('/notion/' + id,{method:'PUT',body:{
            title:cleanTitle(state.title),content:content(state),archived:!state.data.archived_at,revision:state.data.updated_at
          }});
          state.data = updated;
          $('archive-page').textContent = updated.archived_at ? 'Restaurar' : 'Archivar';
          await load();
          break;
        }
        case 'delete': {
          const confirm = $('confirm');
          confirm.returnValue = '';
          confirm.showModal();
          confirm.addEventListener('close', () => {
            if (confirm.returnValue === 'delete') void deletePage(state);
          },{once:true});
          break;
        }
      }
    } catch (error) { setStatus(errorText(error),true); }
  });
  async function deletePage(state) {
    if (note !== state || !await flush(state)) return;
    try {
      await api('/notion/' + state.data.id + '?revision=' + encodeURIComponent(state.data.updated_at),{method:'DELETE'});
      ui.notes.delete(state.data.id);
      await open(null);
      await load();
    } catch (error) { setStatus(errorText(error),true); }
  }
  const allowedImage = /^image\/(?:png|jpeg|gif|webp)$/;
  async function uploadImage(id,file) {
    if (file.size > 8 * 1024 * 1024) throw new Error('La imagen supera el límite de 8 MB.');
    const response = await fetch('/api/v1/notion/' + id + '/images',{
      method:'POST',credentials:'same-origin',headers:{'X-CSRF-Token':session.csrf_token},body:file
    });
    const data = await response.json().catch(() => null);
    if (!response.ok) throw Object.assign(new Error('No se pudo subir la imagen.'),{code:data?.error?.code});
    return data.url;
  }
  function chooseImage(block) {
    imageTarget = {state:note,block};
    $('image-file').value = '';
    $('image-file').click();
  }
  $('image-file').addEventListener('change',async () => {
    const file = $('image-file').files[0], target = imageTarget;
    imageTarget = null;
    if (!file || !target || note !== target.state) return;
    const {state,block} = target;
    setStatus('Subiendo imagen…');
    try {
      const url = await uploadImage(state.data.id,file);
      if (state !== note || !note.blocks.includes(block)) return;
      remember();
      block.raw = M.markdownLink(M.imageParts(block.raw).alt || file.name.replace(/\.[^.]+$/,''),url,true);
      renderBlocks();
      dirty();
    } catch (error) { if (state === note) setStatus(errorText(error),true); }
  });
  $('import').addEventListener('click',() => { $('markdown-file').value = ''; $('markdown-file').click(); });
  const embeddedImage = /^data:(image\/(?:png|jpeg|gif|webp));base64,([A-Za-z0-9+/]+={0,2})$/;
  function imageBlocks(source,visit) {
    const {leading,blocks} = M.parse(source);
    function walk(list,depth) {
      if (depth > 16) return;
      for (const block of list) {
        if (block.type === 'image') visit(block);
        else if (block.type === 'toggle') {
          const match = block.raw.match(/^([^\n]+\n[^\n]+\n)([\s\S]*)(\n<\/details>[ \t]*)$/);
          if (!match) continue;
          const child = M.parse(match[2]);
          walk(child.blocks,depth+1);
          block.nested = {match,child};
        }
      }
    }
    walk(blocks,0);
    function reconstruct(list) {
      for (const block of list) if (block.nested) {
        const {match,child} = block.nested;
        reconstruct(child.blocks);
        block.raw = match[1] + M.serialize(child.leading,child.blocks) + match[3];
      }
    }
    return () => { reconstruct(blocks); return M.serialize(leading,blocks); };
  }
  $('markdown-file').addEventListener('change', async () => {
    const file = $('markdown-file').files[0];
    if (!file || importing || !await flush()) return;
    importing = true;
    $('import').disabled = true;
    let page;
    try {
      if (file.size > 45 * 1024 * 1024) throw new Error('El archivo Markdown supera el límite de importación.');
      const markdown = await file.text();
      const images = new Map();
      const output = imageBlocks(markdown,block => {
        const {alt,url} = M.imageParts(block.raw), match = url.match(embeddedImage);
        if (!match) return;
        if (!images.has(url)) images.set(url,{type:match[1],payload:match[2],blocks:[]});
        images.get(url).blocks.push({block,alt});
        block.raw = M.markdownLink(alt,'',true);
      });
      const size = text => {
        if (text.length > 100_000 || text.length > 50_000 && [...text].length > 50_000) {
          throw new Error('El contenido admite hasta 50 000 caracteres, además de los adjuntos.');
        }
      };
      const title = cleanTitle(file.name.replace(/\.(md|markdown)$/i,'').slice(0,200));
      size(output());
      if (images.size) {
        page = await createPage({title,content:''});
        for (const {type,payload,blocks} of images.values()) {
          if (payload.length > Math.ceil(8 * 1024 * 1024 / 3) * 4) throw new Error('Una imagen supera el límite de 8 MB.');
          const file = new Blob([Uint8Array.fromBase64(payload)],{type});
          const url = await uploadImage(page.id,file);
          for (const {block,alt} of blocks) block.raw = M.markdownLink(alt,url,true);
        }
        const content = output();
        size(content);
        page = await api('/notion/' + page.id,{method:'PUT',body:{title,content,archived:false,revision:page.updated_at}});
      } else page = await createPage({title,content:markdown});
      ui.archived = false; $('search').value = ''; refreshSegment();
      await load();
      await open(page.id,{data:page,imported:true});
    } catch (error) {
      if (page) await api('/notion/' + page.id + '?revision=' + encodeURIComponent(page.updated_at),{method:'DELETE'}).catch(() => {});
      libraryError(error);
    } finally { importing = false; $('import').disabled = false; }
  });
  async function exportMarkdown(state) {
    const images = new Map();
    const output = imageBlocks(content(state),block => {
      const {alt,url} = M.imageParts(block.raw);
      const privateUrl = M.imageUrl(url);
      if (!privateUrl) return;
      if (!images.has(privateUrl)) images.set(privateUrl,[]);
      images.get(privateUrl).push({block,alt});
    });
    let unavailable = false;
    for (const [url,blocks] of images) {
      try {
        const response = await fetch(url,{credentials:'same-origin'});
        const blob = await response.blob();
        if (!response.ok || !allowedImage.test(blob.type)) throw new Error();
        const data = await new Promise((resolve,reject) => {
          const reader = new FileReader();
          reader.onload = () => resolve(reader.result);
          reader.onerror = reject;
          reader.readAsDataURL(blob);
        });
        for (const {block,alt} of blocks) block.raw = M.markdownLink(alt,data,true);
      } catch { unavailable = true; }
    }
    const url = URL.createObjectURL(new Blob([output()],{type:'text/markdown;charset=utf-8'}));
    const link = element('a');
    link.href = url; link.download = cleanTitle(state.title).replace(/[<>:"/\\|?*\u0000-\u001f]/g,'-') + '.md';
    link.click();
    setTimeout(() => URL.revokeObjectURL(url),1000);
    if (unavailable) setStatus('Exportado con enlaces de imágenes que no estaban disponibles.',true);
  }
  const session = {};
  setStatus('Cargando…');
  start().then(async me => {
    Object.assign(session,me);
    ready = true;
    for (const id of ['new','new-empty','import']) $(id).disabled = false;
    await load();
    const id = new URLSearchParams(location.search).get('id');
    if (id) await open(id,{history:true});
    else setStatus('');
  }).catch(error => { libraryError(error); setStatus(errorText(error),true); });
})();
