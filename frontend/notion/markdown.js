(() => {
  'use strict';
  const kinds = [
    ['text', '¶', 'Texto', ''],
    ['h1', 'H1', 'Título 1', '# '],
    ['h2', 'H2', 'Título 2', '## '],
    ['h3', 'H3', 'Título 3', '### '],
    ['bullets', '•', 'Lista con viñetas', '- '],
    ['ordered', '1.', 'Lista numerada', '1. '],
    ['task', '☐', 'Lista de tareas', '- [ ] '],
    ['quote', '❝', 'Cita', '> '],
    ['toggle', '▸', 'Desplegable', '<details>\n<summary>Título</summary>\n\n\n\n</details>'],
    ['code', '‹›', 'Código', '```\n\n```'],
    ['image', '▧', 'Imagen', '![]()'],
    ['table', '⊞', 'Tabla', '| Columna 1 | Columna 2 |\n| --- | --- |\n|  |  |'],
    ['link', '↗', 'Enlace a una nota', ''],
  ];
  const head = /^(#{1,6})[ \t]+/;
  const task = /^([ \t]*[-*+] \[)([ xX])(\] )/;
  const ordered = /^([ \t]*\d+[.)] )/;
  const bullets = /^([ \t]*[-*+] )/;
  const quote = /^([ \t]*> ?)/;
  const fence = /^ {0,3}(`{3,}|~{3,})/;
  const image = /^!\[([^\]\n]*)\]\((.*)\)$/;
  const imagePath = /^\/api\/v1\/(?:notion|notes)\/images\/[a-f\d-]{36}$/i;
  const notePath = /^\/notion\/?\?id=[a-f\d-]{36}$/i;
  const legacyNotePath = /^\/notes\/?\?id=[a-f\d-]{36}$/i;
  const imageUrl = url => imagePath.test(url) ? url.replace('/notes/','/notion/') : '';
  const tableRule = /^\s*\|?\s*:?-{3,}:?\s*(?:\|\s*:?-{3,}:?\s*)+\|?\s*$/;
  const matchType = (line, next = '') => {
    if (head.test(line)) return 'h' + Math.min(line.match(head)[1].length, 3);
    if (task.test(line)) return 'task';
    if (ordered.test(line)) return 'ordered';
    if (bullets.test(line)) return 'bullets';
    if (quote.test(line)) return 'quote';
    if (fence.test(line)) return 'code';
    if (/^<details(?: open)?>\s*$/.test(line)) return 'toggle';
    if (image.test(line)) return 'image';
    if (line.includes('|') && tableRule.test(next)) return 'table';
    return 'text';
  };
  function parse(source) {
    const chunks = source.match(/[^\n]*\n|[^\n]+$/g) || [];
    const lines = chunks.map(line => line.replace(/\r?\n$/, ''));
    const result = [];
    let at = 0, leading = '';
    while (at < lines.length) {
      if (!lines[at].trim()) {
        if (result.length) result.at(-1).after += chunks[at];
        else leading += chunks[at];
        at++;
        continue;
      }
      const start = at++;
      const type = matchType(lines[start], lines[at]);
      if (type === 'code') {
        const opener = lines[start].match(fence)[1];
        const closer = new RegExp('^ {0,3}' + opener[0] + '{' + opener.length + ',}\\s*$');
        while (at < lines.length && !closer.test(lines[at])) at++;
        if (at < lines.length) at++;
      } else if (type === 'toggle') {
        let depth = 1;
        while (at < lines.length && depth) {
          if (/^<details(?: open)?>\s*$/.test(lines[at])) depth++;
          if (/^<\/details>\s*$/.test(lines[at])) depth--;
          at++;
        }
      } else if (type === 'table') {
        at++;
        while (at < lines.length && lines[at].trim() && lines[at].includes('|')) at++;
      } else if (type === 'text' || type === 'quote') {
        while (at < lines.length && lines[at].trim() && matchType(lines[at], lines[at + 1]) === type) at++;
      }
      const whole = chunks.slice(start, at).join('');
      const raw = whole.replace(/\r?\n$/, '');
      result.push({ type, raw, after: whole.slice(raw.length) });
    }
    return { leading, blocks: result };
  }
  function serialize(leading, blocks) {
    return leading + blocks.map(({raw, after}, i) => raw + (after || (i < blocks.length - 1 ? '\n\n' : ''))).join('');
  }
  const prefix = { h1: head, h2: head, h3: head, bullets, ordered, task: /^[ \t]*[-*+] \[[ xX]\] /, quote };
  function field(block) {
    const marker = prefix[block.type] && block.raw.match(prefix[block.type])?.[0] || '';
    return { marker, value: block.raw.slice(marker.length) };
  }
  function destination(value) {
    if (legacyNotePath.test(value)) return value.replace(/^\/notes/,'/notion');
    const image = imageUrl(value);
    if (image) return image;
    if (notePath.test(value) || /^#[a-z\d_-]+$/i.test(value)) return value;
    try {
      const url = new URL(value);
      if (['https:', 'http:', 'mailto:'].includes(url.protocol) && !url.username && !url.password) return url.href;
    } catch {}
    return '';
  }
  function inline(value, target, depth = 0) {
    if (depth > 8) { target.append(value); return; }
    const tokens = /\\([\\`*_\[\]~<>])|(`+)([^`\n]+)\2|\[([^\]\n]{1,300})\]\(([^)\s]{1,2048})\)|(\*{3}|_{3}|\*\*|__|~~|\*|_)(?=\S)([^\n]+?)\6|<u>([^\n]+?)<\/u>/g;
    let at = 0;
    for (const match of value.matchAll(tokens)) {
      target.append(value.slice(at, match.index));
      if (match[1]) target.append(match[1]);
      else if (match[2]) {
        const code = document.createElement('code'); code.textContent = match[3]; target.append(code);
      } else if (match[4]) {
        const href = destination(match[5]);
        if (!href) target.append(match[0]);
        else {
          const link = document.createElement('a'); link.href = href; link.textContent = match[4];
          if (!notePath.test(href) && !href.startsWith('#')) { link.target = '_blank'; link.rel = 'noopener noreferrer'; }
          target.append(link);
        }
      } else {
        if (match[6] === '***' || match[6] === '___') {
          const strong = document.createElement('strong'), emphasis = document.createElement('em');
          inline(match[7],emphasis,depth+1);
          strong.append(emphasis); target.append(strong);
          at = match.index + match[0].length;
          continue;
        }
        const tag = match[8] !== undefined ? 'u' : ({ '**':'strong', '__':'strong', '~~':'s', '*':'em', '_':'em' })[match[6]];
        const node = document.createElement(tag); inline(match[8] ?? match[7], node, depth + 1); target.append(node);
      }
      at = match.index + match[0].length;
    }
    target.append(value.slice(at));
  }
  function cells(row) {
    return row.trim().replace(/^\||(?<!\\)\|$/g,'').split(/(?<!\\)\|/).map(cell => cell.trim());
  }
  function imageParts(raw) {
    const match = raw.match(image);
    if (!match) return {alt:'', url:''};
    const target = match[2].trim().match(/^(?:<([^>]+)>|(\S+?))(?:\s+["'][\s\S]*["'])?$/);
    return {alt:match[1], url:target?.[1] || target?.[2] || ''};
  }
  function markdownLink(label, url, isImage = false) {
    return (isImage ? '!' : '') + '[' + label.replace(/[\]\\\r\n]/g, ' ') + '](' + url + ')';
  }
  function formatSelection(value,start,end,left,right) {
    const selected = value.slice(start,end);
    const before = value.slice(0,start), after = value.slice(end);
    let wrapped = before.endsWith(left) && after.startsWith(right);
    if (wrapped && left === '*') {
      // A single star inside a bold pair belongs to bold, not to italics.
      wrapped = before.match(/\*+$/)[0].length % 2 === 1 && after.match(/^\*+/)[0].length % 2 === 1;
    }
    return wrapped
      ? [start-left.length,end+right.length,selected,[0,selected.length]]
      : [start,end,left + selected + right,[left.length,left.length + selected.length]];
  }
  globalThis.NotesMarkdown = {kinds, parse, serialize, field, inline, cells, imageParts, imageUrl, notePath, destination, markdownLink, formatSelection};
})();
