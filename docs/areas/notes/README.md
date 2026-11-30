# Área Notas

Servicio independiente en `backend/src/modules/notes/`, `frontend/notes/` y el
esquema PostgreSQL `notes`. Core controla sesiones, permisos y activación.
La interfaz se abre en `/notes/` y admite enlaces `/notes/?id=<uuid>`. La API
`/api/v1/notes` y los alias históricos conservan el acceso por propietario.
Tareas y Calendario mantienen sus vínculos existentes.

El editor conserva Markdown como formato de almacenamiento. Usa una barra lateral
de páginas y subpáginas, controles de formato, menú de bloques al escribir `/`,
vista previa de cada bloque y edición del Markdown del bloque al seleccionarlo.
Hay acciones de teclado y menú para reorganizar bloques. El módulo reutiliza
el tema, la sesión y el botón de barra lateral de la suite.

El cliente guarda los cambios con una revisión. Si detecta que otra pestaña
modificó la nota, permite exportar el borrador local antes de recargar. Las
páginas se pueden buscar por título y cuerpo, mover y archivar. Eliminar una
página conserva sus subpáginas en el nivel principal, conserva las tareas
vinculadas y elimina los adjuntos de la página.

Las imágenes PNG, JPEG, GIF y WebP se suben como adjuntos privados. El navegador
las carga bajo demanda desde Santolv. Al exportar, sus bytes se incorporan al
Markdown como URLs de datos para que se puedan importar de nuevo. Los enlaces
a imágenes externas se conservan y se pueden abrir de forma explícita.

Comprobar `node frontend/notes/markdown.test.cjs` y, desde `backend/`,
`cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`
y `cargo test --locked` con un PostgreSQL de pruebas.
