// «Compartir» for the office editors: one component, the same button in the same place (the
// suite's top bar, on the right) and the same dialog in WordCraft, GridCraft, DeckCraft and
// PdfCraft. It manages the opened Drive file's permissions through Drive's own grants API, so who
// may open, edit or manage the file is exactly what Drive shows. The editors' own share buttons are
// left as they are.
(() => {
  'use strict';
  const ROLES = [[1, 'Lector', 'Puede ver y descargar'], [2, 'Editor', 'Puede modificar el contenido'], [3, 'Gestor', 'Puede modificar y compartir']];
  const ICON = '<svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="9" cy="8" r="3.2"/><path d="M3.5 19a5.5 5.5 0 0 1 11 0"/><path d="M17 8v6m-3-3h6"/></svg>';

  function element(tag, props = {}, children = []) {
    const node = Object.assign(document.createElement(tag), props);
    for (const child of [].concat(children)) node.append(child);
    return node;
  }
  function roleSelect(value) {
    const select = element('select', {className: 'office-share-role'});
    for (const [role, name, hint] of ROLES) select.append(element('option', {value: String(role), textContent: name, title: hint, selected: role === value}));
    return select;
  }
  function message(error) {
    if (error?.status === 403 || error?.status === 404 || error?.code === 'not_found' || error?.code === 'forbidden')
      return 'No se encontró esa cuenta o no tienes permiso para compartir este archivo.';
    if (error?.code === 'invalid_username') return 'Escribe un nombre de usuario válido.';
    return error?.message || 'No se pudo completar la operación.';
  }

  /// Put the «Compartir» button in `container`. `file()` is the opened Drive file (null while
  /// there is none: a new document is shared once it is saved); `api(path, options)` is the page's
  /// API call (session cookie, CSRF and idempotency headers); `notice(text)` tells the user.
  function mount({container, file, api, notice = () => {}}) {
    const button = element('button', {type: 'button', className: 'office-share-button', title: 'Compartir con otras personas'});
    button.innerHTML = ICON + '<span>Compartir</span>';
    button.setAttribute('aria-haspopup', 'dialog');
    container.append(button);

    const status = element('p', {className: 'office-share-status', role: 'status'});
    const username = element('input', {name: 'username', placeholder: 'Nombre de usuario', autocomplete: 'off', required: true, maxLength: 64, spellcheck: false});
    username.setAttribute('aria-label', 'Nombre de usuario');
    const role = roleSelect(2);
    role.setAttribute('aria-label', 'Permiso');
    const add = element('button', {type: 'submit', className: 'office-share-primary', textContent: 'Compartir'});
    const form = element('form', {className: 'office-share-form'}, [username, role, add]);
    const list = element('ul', {className: 'office-share-list'});
    const title = element('h2', {id: 'office-share-title'});
    const link = element('button', {type: 'button', className: 'office-share-link', textContent: 'Copiar enlace'});
    const done = element('button', {type: 'button', className: 'office-share-primary', textContent: 'Listo'});
    const dialog = element('dialog', {className: 'office-share'}, [
      title,
      form,
      element('h3', {textContent: 'Personas con acceso'}),
      list,
      status,
      element('div', {className: 'office-share-actions'}, [link, done])
    ]);
    dialog.setAttribute('aria-labelledby', 'office-share-title');
    document.body.append(dialog);

    const say = (text, kind = 'info') => { status.textContent = text; status.dataset.state = kind; };
    let grants = [];

    async function load() {
      const node = file();
      list.replaceChildren(element('li', {className: 'office-share-empty', textContent: 'Cargando…'}));
      try {
        const data = await api('/nodes/' + encodeURIComponent(node.id) + '/grants');
        grants = data.items || [];
        form.querySelectorAll('input,select,button').forEach(c => { c.disabled = false; });
        render();
      } catch (error) {
        grants = [];
        list.replaceChildren(element('li', {className: 'office-share-empty', textContent: 'Solo quien gestiona este archivo puede ver y cambiar con quién se comparte.'}));
        form.querySelectorAll('input,select,button').forEach(c => { c.disabled = true; });
        if (error?.status !== 403 && error?.status !== 404) say(message(error), 'error');
      }
    }
    function render() {
      if (!grants.length) {
        list.replaceChildren(element('li', {className: 'office-share-empty', textContent: 'Aún no lo has compartido con nadie.'}));
        return;
      }
      list.replaceChildren(...grants.map(grant => {
        const name = grant.user_id ? (grant.username || 'Cuenta') : (grant.space_name || 'Espacio');
        const initials = element('span', {className: 'office-share-avatar', textContent: name.slice(0, 1).toUpperCase(), ariaHidden: 'true'});
        const select = roleSelect(grant.role);
        select.setAttribute('aria-label', 'Permiso de ' + name);
        const subject = grant.user_id ? {user_id: grant.user_id} : {subject_space_id: grant.subject_space_id};
        select.addEventListener('change', () => change(() => api('/nodes/' + encodeURIComponent(file().id) + '/grants', {method: 'PUT', body: {...subject, role: Number(select.value)}}), 'Permiso actualizado.'));
        const remove = element('button', {type: 'button', className: 'office-share-remove', textContent: 'Quitar'});
        remove.setAttribute('aria-label', 'Quitar el acceso de ' + name);
        remove.addEventListener('click', () => change(() => api('/nodes/' + encodeURIComponent(file().id) + '/grants/revoke', {method: 'POST', body: subject}), 'Acceso quitado.'));
        return element('li', {}, [initials, element('span', {className: 'office-share-name', textContent: name}), select, remove]);
      }));
    }
    async function change(run, done) {
      say('Guardando…', 'pending');
      try { await run(); say(done, 'saved'); } catch (error) { say(message(error), 'error'); }
      await load();
    }

    form.addEventListener('submit', async event => {
      event.preventDefault();
      const name = username.value.trim();
      if (!name) return;
      await change(async () => {
        await api('/nodes/' + encodeURIComponent(file().id) + '/grants', {method: 'PUT', body: {username: name, role: Number(role.value)}});
        username.value = '';
      }, 'Compartido con ' + name + '.');
    });
    link.addEventListener('click', async () => {
      const url = location.origin + location.pathname + '?node=' + encodeURIComponent(file().id);
      try { await navigator.clipboard.writeText(url); say('Enlace copiado. Solo podrán abrirlo las personas con acceso.', 'saved'); }
      catch { say(url, 'info'); }
    });
    done.addEventListener('click', () => dialog.close());
    button.addEventListener('click', () => {
      const node = file();
      if (!node) {
        notice('Guarda el documento en Drive para compartirlo.');
        return;
      }
      title.textContent = 'Compartir «' + node.name + '»';
      say('');
      dialog.showModal();
      username.focus();
      load();
    });
    return {button};
  }

  window.SantolvShare = {mount};
})();
