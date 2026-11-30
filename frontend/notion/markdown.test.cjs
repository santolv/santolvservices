'use strict';
const assert = require('node:assert/strict');
require('./markdown.js');
const M = globalThis.NotesMarkdown;
const source = [
  '', '# Título', '', '**Negrita** *cursiva* <u>subrayado</u> ~~tachado~~',
  '- Primera', '- [x] Hecha', '1. Numerada', '> Una cita', '> Continúa', '',
  '```rust', 'fn main() {}', '```', '', '![Imagen](https://example.test/foo.png)', '',
  '| A | B |', '| --- | --- |', '| uno \\| dos | tres |', '',
  '<details>', '<summary>Más</summary>', '', 'Contenido', '', '</details>', '',
  '[Vínculo](/notes/?id=12345678-1234-1234-1234-123456789abc)', '',
].join('\r\n');
const parsed = M.parse(source);
assert.deepEqual(parsed.blocks.map(block => block.type), [
  'h1','text','bullets','task','ordered','quote','code','image','table','toggle','text',
]);
assert.equal(M.serialize(parsed.leading, parsed.blocks), source);
assert.equal(M.field(parsed.blocks[3]).value, 'Hecha');
assert.deepEqual(M.cells('| uno \\| dos | tres |'),['uno \\| dos','tres']);
assert.deepEqual(M.imageParts('![Alt](<https://example.test/x(y).png> "Title")'),{
  alt:'Alt',url:'https://example.test/x(y).png',
});
assert.equal(M.imageParts('![Alt]()').url,'');
assert.equal(M.destination('javascript:alert(1)'), '');
assert.equal(M.destination('//example.test'), '');
assert.equal(M.destination('https://secret@example.test'), '');
assert.equal(M.destination('/notes/?id=12345678-1234-1234-1234-123456789abc'),'/notion/?id=12345678-1234-1234-1234-123456789abc');
assert.equal(M.imageUrl('/api/v1/notes/images/12345678-1234-1234-1234-123456789abc'),'/api/v1/notion/images/12345678-1234-1234-1234-123456789abc');
assert.equal(M.serialize('', [{type:'text',raw:'uno',after:''},{type:'text',raw:'dos',after:''}]),'uno\n\ndos');
assert.deepEqual(M.formatSelection('**texto**',2,7,'*','*'),[2,7,'*texto*',[1,6]]);
assert.deepEqual(M.formatSelection('***texto***',3,8,'*','*'),[2,9,'texto',[0,5]]);
assert.deepEqual(M.formatSelection('*texto*',1,6,'*','*'),[0,7,'texto',[0,5]]);
const node = tag => ({tag,children:[],append(...children){this.children.push(...children)}});
global.document = {createElement:node};
const formatted = node('p');
M.inline('***Enfático*** <u>~~tachado~~</u> [mal](javascript:alert)',formatted);
assert.equal(formatted.children.find(child=>child.tag==='strong').children.find(child=>child.tag==='em').children.join(''),'Enfático');
assert.equal(formatted.children.find(child=>child.tag==='u').children.find(child=>child.tag==='s').children.join(''),'tachado');
assert(!formatted.children.some(child=>child.tag==='a'));
delete global.document;
console.log('Markdown de Notas: bloques, preservación, enlaces y adjuntos.');
