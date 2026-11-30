// Sharing dialog opened by the toolbar button inside each Craft.
(() => {
  'use strict';
  const ROLES = [[1, 'Lector', 'Puede ver y descargar'], [2, 'Editor', 'Puede modificar el contenido'], [3, 'Gestor', 'Puede modificar y compartir']];

  function element(tag, props = {}, children = []) {
    const node = Object.assign(document.createElement(tag), props);
    for (const child of [].concat(children)) node.append(child);
    return node;
  }
  function roleSelect(value, canGrantManager = false) {
    const select = element('select', {className: 'office-share-role'});
    for (const [role, name, hint] of ROLES.filter(([role]) => role < 3 || canGrantManager)) select.append(element('option', {value: String(role), textContent: name, title: hint, selected: role === value}));
    return select;
  }
  function message(error) {
    if (error?.code === 'grant_outside_scope') return 'Tu rol no permite cambiar este permiso.';
    if (error?.status === 403 || error?.status === 404 || error?.code === 'not_found' || error?.code === 'forbidden')
      return 'No se encontró esa cuenta o no tienes permiso para compartir este archivo.';
    if (['owner_grant_protected', 'own_grant_protected'].includes(error?.code))
      return 'El permiso del propietario y tu propio permiso están protegidos.';
    if (error?.code === 'invalid_username') return 'Escribe un nombre de usuario válido.';
    return error?.message || 'No se pudo completar la operación.';
  }

  function mount({file, api}) {
    const status = element('p', {className: 'office-share-status', role: 'status'});
    const username = element('input', {name: 'username', placeholder: 'Nombre de usuario', autocomplete: 'off', required: true, maxLength: 64, spellcheck: false});
    username.setAttribute('aria-label', 'Nombre de usuario');
    const role = roleSelect(2);
    role.name = 'permission';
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
    let canGrantManager = false;
    let generation = 0;
    let busy = false;
    let rendered = '';
    const path = node => '/nodes/' + encodeURIComponent(node.id) + '/grants';
    const formRole = () => form.elements.permission;

    function access(level) {
      const allowed = level === 3;
      document.documentElement.toggleAttribute('data-office-share', allowed);
      if (!allowed && dialog.open) dialog.close();
    }

    async function load(background = false) {
      const node = file();
      const request = ++generation;
      if (!background) {
        form.hidden = true;
        list.replaceChildren(element('li', {className: 'office-share-empty', textContent: 'Cargando…'}));
      }
      try {
        const first = await api(path(node));
        const grants = [...first.items];
        let cursor = first.next_cursor;
        while (cursor && request === generation && dialog.open) {
          const page = await api(path(node) + '?after=' + encodeURIComponent(cursor));
          grants.push(...page.items);
          cursor = page.next_cursor;
        }
        if (request !== generation || !dialog.open || file()?.id !== node.id) return;
        const snapshot = JSON.stringify([first.owner, first.can_grant_manager, grants]);
        if (background && rendered === snapshot) return;
        rendered = snapshot;
        canGrantManager = first.can_grant_manager;
        const currentRole = formRole();
        const selected = Number(currentRole.value);
        const desired = selected === 3 && !canGrantManager ? 2 : selected || 2;
        currentRole.replaceChildren(...roleSelect(desired, canGrantManager).options);
        render(first.owner, grants.filter(grant => grant.user_id !== first.owner.user_id), node);
        form.hidden = false;
        if (!dialog.contains(document.activeElement) || document.activeElement === done) username.focus();
      } catch (error) {
        if (request !== generation || !dialog.open) return;
        list.replaceChildren();
        if (error?.status === 403 || error?.status === 404) access(0);
        else say(message(error), 'error');
      }
    }
    function row(name, controls) {
      return element('li', {}, [
        element('span', {className: 'office-share-avatar', textContent: name.slice(0, 1).toUpperCase(), ariaHidden: 'true'}),
        element('span', {className: 'office-share-name', textContent: name}),
        ...controls
      ]);
    }
    function render(owner, grants, node) {
      const ownerRow = row(owner.username, [element('span', {className: 'office-share-fixed', textContent: 'Propietario'})]);
      list.replaceChildren(ownerRow, ...grants.map(grant => {
        const name = grant.user_id ? (grant.username || 'Cuenta') : (grant.space_name || 'Espacio');
        if (!grant.manageable) {
          return row(name, [element('span', {className: 'office-share-fixed', textContent: ROLES.find(([id]) => id === grant.role)?.[1] || ''})]);
        }
        const select = roleSelect(grant.role, canGrantManager);
        select.setAttribute('aria-label', 'Permiso de ' + name);
        const subject = grant.user_id ? {user_id: grant.user_id} : {subject_space_id: grant.subject_space_id};
        select.addEventListener('change', () => change(() => api(path(node), {method: 'PUT', body: {...subject, role: Number(select.value)}}), 'Permiso actualizado.'));
        const remove = element('button', {type: 'button', className: 'office-share-remove', textContent: 'Quitar'});
        remove.setAttribute('aria-label', 'Quitar el acceso de ' + name);
        remove.addEventListener('click', () => change(() => api(path(node) + '/revoke', {method: 'POST', body: subject}), 'Acceso quitado.'));
        return row(name, [select, remove]);
      }));
    }
    async function change(run, done) {
      if (busy) return;
      busy = true;
      form.inert = list.inert = true;
      say('Guardando…', 'pending');
      try {
        await run();
        say(done, 'saved');
      } catch (error) {
        say(message(error), 'error');
      } finally {
        if (dialog.open) await load();
        form.inert = list.inert = false;
        busy = false;
      }
    }

    form.addEventListener('submit', event => {
      event.preventDefault();
      const name = username.value.trim();
      const node = file();
      if (!name || !node) return;
      change(async () => {
        await api(path(node), {method: 'PUT', body: {username: name, role: Number(formRole().value)}});
        username.value = '';
      }, 'Compartido con ' + name + '.');
    });
    link.addEventListener('click', async () => {
      const url = location.origin + location.pathname + '?node=' + encodeURIComponent(file().id);
      try { await navigator.clipboard.writeText(url); say('Enlace copiado. Solo podrán abrirlo las personas con acceso.', 'saved'); }
      catch { say(url, 'info'); }
    });
    done.addEventListener('click', () => dialog.close());
    dialog.addEventListener('close', () => { generation++; });
    addEventListener('santolv:office-share', () => {
      const node = file();
      if (!node || dialog.open || !document.documentElement.hasAttribute('data-office-share')) return;
      title.textContent = 'Compartir «' + node.name + '»';
      say('');
      dialog.showModal();
      load();
    });
    return {access, refresh: () => { if (dialog.open && !busy) load(true); }};
  }

  window.SantolvShare = {mount};
})();
