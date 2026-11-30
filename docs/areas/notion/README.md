# Área Notion

Editor Markdown por bloques de Santolv. Usa `frontend/notion/`,
`backend/src/modules/notion/` y las tablas PostgreSQL `notion.pages` y
`notion.images`. Abre en `/notion/` y usa `/api/v1/notion`. Core controla
sesiones, permisos y activación mediante el identificador `notion`.

La migración 0030 copia una vez la biblioteca que ya estuvo disponible en el
editor por bloques, con propietarios, UUID, Markdown, archivo, jerarquía e
imágenes. Las tablas de Notas conservan los datos de origen y cada módulo
guarda sus cambios por separado. El editor interpreta los enlaces relativos y
las rutas de imágenes anteriores dentro de Notion sin modificar el Markdown
almacenado. Las páginas copiadas ofrecen un enlace a las tareas de su nota
original. La activación y las denegaciones iniciales proceden de Notas y se
pueden administrar por separado desde entonces.

El editor permite organizar páginas y subpáginas, abrir el menú de bloques
con `/`, usar las acciones de formato y teclado, buscar y exportar o importar
Markdown con imágenes. La escritura usa revisiones para proteger el borrador
frente a una modificación concurrente.

Comprobar `node frontend/notion/markdown.test.cjs` y, desde `backend/`,
`cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`
y `cargo test --locked` con un PostgreSQL de pruebas.
