import i18n from "i18next";
import { initReactI18next } from "react-i18next";

const es = {
  title: "Coordinador",
  login: { heading: "Acceso de administración", password: "Contraseña", submit: "Entrar", failed: "Contraseña incorrecta o demasiados intentos." },
  nav: { dashboard: "Inicio", jobs: "Trabajos", workers: "Colaboradores", catalog: "Catálogo", search: "Buscar", settings: "Ajustes", logout: "Salir" },
  status: {
    pending: "En cola", resolving: "Preparando", searching: "Buscando", awaiting_verification: "Por revisar", assigned: "Empezando",
    running: "Subiendo", paused: "En pausa", retrying: "Falló · se reintentará al final", reused: "Ya estaba publicado", completed: "Publicado",
    failed: "Falló", cancelled: "Cancelado",
  },
  home: {
    queued: "En cola", uploading: "Subiendo ahora", today: "Publicados hoy", people: "Colaboradores conectados",
    queuedHint: "{{failed}} fallidos", uploadingHint: "{{speed}} en total", todayHint: "{{total}} en el catálogo", peopleHint: "de {{total}} registrados",
    nowTitle: "Subiendo ahora", nowEmpty: "Nadie está subiendo nada en este momento.", recentTitle: "Publicado recientemente", recentEmpty: "Aún no se ha publicado nada.",
    queue: "Cola", queueHint: "Pausar detiene las asignaciones nuevas; lo que ya se está subiendo termina.", seeAll: "Ver todo",
    totals: "Totales", uploaded: "Publicado", downloaded: "Descargado", reused: "Reutilizado", review: "Por revisar",
    replicaTitle: "Réplicas en Omicron",
    replicaGated: "Newznab sirve los NZB verificados en Omicron.",
    replicaOpen: "Newznab también sirve los NZB completos. No hay comprobadores de Omicron disponibles.",
    replicaVerified: "Verificados", replicaPending: "Pendientes", replicaIncomplete: "Incompletos",
    replicaUnavailable: "No disponibles", replicaQueued: "Tareas en cola", replicaLeased: "Tareas asignadas",
    spools: "Spools detectados", noSpools: "Todavía no se han detectado spools.", otherSpool: "Spool {{id}}",
    spoolWorkers_one: "{{count}} worker conectado", spoolWorkers_other: "{{count}} workers conectados",
  },
  settings: { groupNotify: "Avisos y copias", groupData: "Metadatos", groupAccess: "Acceso y colaboradores", groupApp: "App de escritorio", groupReplica: "Verificación de réplicas",
    replicaTitle: "Cuentas Omicron de respaldo",
    replicaHelp: "Opcional (hasta {{max}} cuentas). El coordinador las usa para comprobar Omicron cuando ningún worker toma una tarea. Cada comprobación usa hasta 4 conexiones.",
    replicaEmpty: "Sin cuentas de respaldo. Los workers con acceso a Omicron pueden comprobar los NZB.",
    replicaAdd: "Añadir cuenta", replicaEdit: "Editar", replicaCancel: "Cancelar", replicaDelete: "Borrar",
    replicaDeleteConfirm: "¿Borrar la cuenta de respaldo «{{label}}»?",
    replicaLabel: "Etiqueta", replicaLabelPlaceholder: "p. ej. Omicron / Easynews",
    replicaHost: "Servidor (host)", replicaHostPlaceholder: "news.easynews.com",
    replicaPort: "Puerto", replicaTls: "Usar TLS (recomendado)",
    replicaUser: "Usuario", replicaPass: "Contraseña",
    replicaPassKeep: "Guardada (vacía para conservarla)",
    replicaConnections: "Conexiones (1–20)",
    replicaTest: "Probar conexión", replicaTesting: "Probando…",
    replicaTestOk: "Conexión y STAT correctos ({{ms}} ms)",
    replicaSaved: "Cuenta guardada",
    replicaDeleted: "Cuenta eliminada",
    replicaMaxReached: "Límite de {{max}} cuentas alcanzado.",
    replicaConnsShort: "{{n}} con.",
    tmdb: "TMDB (portadas y títulos)", tmdbHelp: "Con una clave de la API de TMDB el panel muestra portada, título, año y sinopsis de cada película o serie. Sin clave todo sigue funcionando solo con el id. Se pide cada id una vez y se guarda.", tmdbKey: "Clave de API (v3) o token de lectura (v4)", tmdbKeySet: "Guardada (escribe otra para cambiarla)", tmdbTest: "Comprobar clave", tmdbTested: "La clave funciona", tmdbRemove: "Quitar clave", tmdbStatus: "{{cached}} títulos guardados · {{pending}} pendientes", tmdbErr_invalid_key: "TMDB rechazó la clave: revisa que esté bien copiada.", tmdbErr_network: "No se pudo contactar con TMDB; se reintentará solo.", tmdbOff: "Sin clave: se muestran solo los ids.",
    enroll: "Tokens de incorporación", enrollHelp: "Genera un token de un solo uso para que un colaborador conecte su app.",
    telegram: "Respaldo de NZB en Telegram", telegramHelp: "Cada NZB generado se envía también a este grupo, con nombre, tamaño y SHA-256 de cada archivo. Crea un bot con @BotFather, añádelo al grupo y pega aquí su token y el id del grupo.", token: "Token del bot", tokenSet: "Guardado (escribe uno nuevo para cambiarlo)", chat: "Id del grupo o canal (p. ej. -1001234567890 o @canal)", remove: "Quitar Telegram", test: "Enviar prueba", tested: "Mensaje de prueba enviado", stats: "Resumen horario en Telegram", statsHelp: "Cada hora en punto el bot publica el número de contenidos, los TB subidos y el top 3 del ranking (con lo ganado en la última hora). Usa el token del bot de arriba. El id del tema es el número final del enlace de cualquier mensaje del tema (t.me/c/…/ID_TEMA/…); vacío = tema General.", statsChat: "Id del grupo (p. ej. -1001234567890)", statsTopic: "Id del tema (opcional)", statsSend: "Enviar ahora", statsSent: "Resumen enviado", statsRemove: "Desactivar resumen", statsNeedsToken: "Primero guarda el token del bot arriba.", version: "Versión recomendada del worker", versionHelp: "Los colaboradores con una versión anterior verán un aviso. Vacío = la más nueva que se haya conectado.", minVersion: "Versión mínima obligatoria del worker", minVersionHelp: "Los workers con una versión inferior no recibirán nuevos trabajos hasta que actualicen. Vacío = sin restricción.", save: "Guardar", saved: "Guardado",
    community: "Comunidad en la app", communityOn: "Mostrar la actividad de la red a los colaboradores",
    communityHelp: "En el Inicio de la app, cada colaborador ve a los demás por su apodo (o «Anónimo»), lo que se está subiendo, la velocidad de todos, el ranking y el progreso del catálogo. Nunca se muestran nombres de equipo, enlaces ni cuentas." },
  dash: {
    workers: "Workers", connected: "conectados", available: "Disponibles", resting: "Descansando",
    pending: "Pendientes", active: "Activos", completed: "Completados", failed: "Fallidos", reused: "Reutilizados",
    downloaded: "Datos descargados", uploaded: "Datos publicados", nzbGenerated: "NZB generados", nzbImported: "NZB importados",
    pendingReview: "Coincidencias por revisar", saved: "Ahorro estimado", savedHint: "Estimado (no medido): tamaño del contenido ya disponible",
    queue: "Cola", pause: "Pausar cola", resume: "Reanudar cola", export: "Exportar metadatos",
  },
  queue: {
    running: "En marcha", paused: "En pausa", pause: "Pausar trabajos", resume: "Reanudar trabajos",
    pausedNotice: "Los trabajos están en pausa: no se reparte nada nuevo. Lo que ya se estaba subiendo termina.",
  },
  jobs: {
    import: "Importar enlaces", importHelp: "Una línea por enlace con todas las columnas, en este orden (la cabecera es opcional). Los espacios no necesitan comillas; pon entre comillas solo lo que lleve comas (p. ej. \"eng, esp\"). Las líneas incompletas no se suben.", rejectedLine: "Línea {{line}}: {{problem}}", problem: { columns: "faltan o sobran columnas (¿comas sin comillas?)", tmdb: "id de TMDB no válido", season: "temporada no válida", episode: "episodio no válido", link: "enlace no válido", priority: "prioridad no válida (−1000 a 1000)", quality: "falta la calidad", audio: "falta el audio", looks_like_movie: "tiene las columnas de una película: elige «Películas»", looks_like_series: "tiene las columnas de una serie: elige «Series»" },
    priority: "Prioridad", add: "Añadir", file: "Archivo TXT/CSV (cualquier tamaño)", removeFile: "Quitar", importing: "Importando… parte {{done}} de {{total}}", result: "{{added}} añadidos · {{duplicates}} duplicados · {{invalid}} no válidos · {{existing}} repetidos (irán después de lo nuevo)", repeated: "Repetido", repeatedHint: "Este contenido ya está subido o subiéndose: se subirá después de todo lo nuevo", bulk: { selected: "{{count}} seleccionados", selectAll: "Seleccionar los {{count}} que coinciden con el filtro", selectPage: "Seleccionar la página", clear: "Quitar selección", deleteConfirm: "¿Eliminar {{count}} trabajos? Los que estén en curso se saltan; lo publicado sigue en el catálogo.", priorityPrompt: "Nueva prioridad (−1000 a 1000):", result: "{{done}} hechos · {{skipped}} saltados (no aplicaba)" }, page: { range: "{{from}}–{{to}} de {{total}}", of: "Página {{page}} de {{pages}}", perPage: "{{n}} por página", size: "Tamaño de página" },
    addLinks: "Añadir enlaces", searchPlaceholder: "Buscar por enlace", round: "Ronda extra {{n}} de 3", roundHint: "Falló varias veces: se volvió a poner en cola cuando terminó todo lo demás.", title: "Contenido", openLink: "Abrir enlace", editMeta: "Editar datos", added: "Añadido {{when}}", delayed: "Reintento {{when}}", delayedHint: "El enlace está confirmadamente caído: el worker pidió esperar antes de reintentarlo.",
    filter: "Filtrar", all: "Todos", link: "Enlace", state: "Estado", attempts: "Intentos", progress: "Progreso",
    actions: "Acciones", cancel: "Cancelar", retry: "Reintentar", nzb: "NZB", empty: "No hay trabajos.",
    delete: "Eliminar", deleteConfirm: "¿Eliminar este trabajo de la lista? Lo ya publicado sigue en el catálogo (bórralo desde allí si hace falta) y el enlace se podrá volver a importar.",
  },
  workers: {
    enroll: "Incorporar un worker", label: "Nombre/etiqueta", hours: "Validez (horas)", create: "Generar token",
    tokenOnce: "Cópialo ahora: no se volverá a mostrar. Caduca en {{hours}} h y sólo sirve una vez.",
    invite: "Invitar colaborador", uploadingNow: "Subiendo", idle: "Sin trabajo ahora", speed: "Velocidad", totals: "{{done}} publicados · {{failed}} fallidos · {{up}} subidos", device: "Equipo", anonymous: "Sin apodo", seen: "visto {{when}}",
    name: "Nombre", status: "Estado", lastSeen: "Última conexión", done: "Completados", revoke: "Revocar", revoked: "Revocado", outdated: "Obsoleto (< v{{min}})", outdatedNotice_one: "{{count}} colaborador conectado usa una versión anterior a v{{min}} y no recibirá trabajos hasta actualizar.", outdatedNotice_other: "{{count}} colaboradores conectados usan una versión anterior a v{{min}} y no recibirán trabajos hasta actualizar.", empty: "Aún no hay workers.", nick: "Apodo: {{nick}}",
    confirmRevoke: "¿Revocar este worker? Perderá el acceso y su trabajo activo volverá a la cola.",
  },
  media: { movies: "Películas", series: "Series", all: "Todos", kind: "Tipo", movie: "Película", serie: "Serie", tmdb_id: "Id TMDB", season: "Temporada", episode: "Episodio", quality: "Calidad", audio: "Audio", missing: "Sin datos", edit: "Editar", save: "Guardar", cancel: "Cancelar" },
  catalog: {
    searchTitle: "Buscar título, archivo o SHA-256", count: "{{count}} títulos", files_one: "{{count}} archivo", files_other: "{{count}} archivos", episodes_one: "{{count}} episodio", episodes_other: "{{count}} episodios", seasons_one: "{{count}} temporada", seasons_other: "{{count}} temporadas", season: "Temporada {{n}}", unidentified: "Sin identificar", noOverview: "Sin sinopsis.", onTmdb: "Ver en TMDB", filesTitle: "Archivos", tools: "Herramientas", anyConfidence: "Cualquier confianza", published: "Publicado {{when}}", uploadedBy: "subido por {{who}}", invite: "invitación «{{label}}»", editMeta: "Editar datos",
    search: "Buscar por nombre o SHA-256", confidence: "Confianza", name: "Nombre", size: "Tamaño", origin: "Procedencia",
    download: "Descargar NZB", confirm: "Confirmar", reject: "Descartar", importNzb: "Importar NZB", shaPrompt: "SHA-256 verificado del contenido:",
    reidentify: "Re-identificar", history: "Registro", historyEmpty: "Sin eventos registrados todavía.", originalLabel: "Original",
    warn: { duration_mismatch: "Duración no coincide", audio_mismatch: "Audio no coincide", latino_audio: "Audio latino", tmdb_not_found: "ID TMDB no encontrado", episode_unknown: "Episodio sin detectar" },
    matchStatus: { needs_review: "Revisar identificación", unidentified: "Sin identificar", skipped: "Omitido" },
    source: { csv: "CSV", tmdbid_tag: "Etiqueta TMDB", imdb_tag: "Etiqueta IMDb", filename: "Nombre", parent_folder: "Carpeta", container_title: "Título MKV/MP4", manual: "Manual", unidentified: "Sin identificar", unidentified_checked: "Sin coincidencia", skipped_non_video: "No vídeo" },
    empty: "El catálogo está vacío.",
    replicaColumn: "Réplica",
    anyReplica: "Cualquier réplica",
    replicaCheckNow: "Comprobar ahora",
    replicaQueued: "Comprobación encolada",
    replicaCoordinator: "Coordinador", replicaReports_one: "{{count}} comprobación", replicaReports_other: "{{count}} comprobaciones",
    replicaSegments: "{{present}} de {{total}} segmentos",
    replica: {
      verified: "✓ Verificado",
      pending: "Pendiente",
      incomplete: "Incompleto {{present}} de {{total}}",
      incompleteShort: "Incompleto",
      corrupt: "Corrupto",
      unavailable: "No disponible",
      unchecked: "Sin comprobar",
      ok: "OK",
      missing: "Faltan segmentos",
    },
    delete: "Eliminar", deleteConfirm: "¿Eliminar «{{name}}» del catálogo? Si era el único archivo de su NZB, también se borra el NZB y el trabajo queda como fallido para poder reintentarlo.",
  },
  externalQueue: {
    counts: { total: "Total", pending: "Pendientes", stored: "Guardados", sending: "Enviando", sent: "Enviados", failed: "Fallidos", uncertain: "Sin confirmar" },
    open: "Cola externa de NZB", title: "Cola de NZB externos", help: "La lista se carga al abrir este panel y muestra 25 elementos por página. Pega un array JSON o { items: [...] } con guid, title y media; añadirlos los encola para procesamiento.", json: "Lote JSON", chooseFile: "Elegir JSON", enqueue: "Añadir a la cola", enqueueConfirm: "¿Encolar {{count}} elementos?", queued: "{{count}} elementos añadidos a la cola.", name: "Título / GUID", state: "Estado", attempts: "Intentos", telegram: "Mensaje de Telegram", error: "Último error", retry: "Reintentar", retryConfirm: "¿Reintentar «{{title}}»?", retryUncertainConfirm: "El resultado anterior puede haber entregado el NZB. Reintentar «{{title}}» podría enviar un duplicado. ¿Continuar?", empty: "No hay elementos en esta página.", previous: "Anterior", next: "Siguiente", page: "Página {{page}}",
  },
  search: {
    placeholder: "Nombre del contenido autorizado", go: "Buscar", internal: "Catálogo interno", external: "Indexadores",
    noIndexers: "No hay indexadores configurados (es opcional). Sólo se busca en el catálogo interno.",
    import: "Importar para revisión", imported: "Importado como coincidencia probable: revísalo en el catálogo.",
    warning: "Coincidir en nombre y tamaño no prueba que sea el mismo archivo. Nada se reutiliza sin confirmación.",
  },
  states: {
    pending: "pendiente", assigned: "asignado", running: "en curso", retrying: "reintentando", completed: "completado",
    failed: "fallido", cancelled: "cancelado", reused: "reutilizado", paused: "pausado",
    available: "disponible", transferring: "transfiriendo", resting: "descansando", outside_schedule: "fuera de horario",
    quota_reached: "cuota alcanzada", provider_restricted: "restringido por el proveedor", disconnected: "desconectado",
    confirmed: "confirmada", probable: "probable", unverified: "sin verificar",
    local_generated: "publicado por workers", indexer: "indexador", manual_import: "importado",
  },
  common: { refresh: "Actualizar", error: "Error", lang: "English" },
};

const en: typeof es = {
  title: "Coordinator",
  login: { heading: "Administration", password: "Password", submit: "Sign in", failed: "Wrong password or too many attempts." },
  nav: { dashboard: "Home", jobs: "Jobs", workers: "Collaborators", catalog: "Catalog", search: "Search", settings: "Settings", logout: "Sign out" },
  status: {
    pending: "Queued", resolving: "Preparing", searching: "Searching", awaiting_verification: "To review", assigned: "Starting",
    running: "Uploading", paused: "Paused", retrying: "Failed · will retry at the end", reused: "Already published", completed: "Published",
    failed: "Failed", cancelled: "Cancelled",
  },
  home: {
    queued: "Queued", uploading: "Uploading now", today: "Published today", people: "Collaborators online",
    queuedHint: "{{failed}} failed", uploadingHint: "{{speed}} in total", todayHint: "{{total}} in the catalog", peopleHint: "of {{total}} registered",
    nowTitle: "Uploading now", nowEmpty: "Nobody is uploading right now.", recentTitle: "Recently published", recentEmpty: "Nothing has been published yet.",
    queue: "Queue", queueHint: "Pausing stops new assignments; uploads in progress finish.", seeAll: "See all",
    totals: "Totals", uploaded: "Published", downloaded: "Downloaded", reused: "Reused", review: "To review",
    replicaTitle: "Omicron replicas",
    replicaGated: "Newznab serves NZBs verified on Omicron.",
    replicaOpen: "Newznab also serves complete NZBs. No Omicron checker is available.",
    replicaVerified: "Verified", replicaPending: "Pending", replicaIncomplete: "Incomplete",
    replicaUnavailable: "Unavailable", replicaQueued: "Queued tasks", replicaLeased: "Leased tasks",
    spools: "Detected spools", noSpools: "No spools detected yet.", otherSpool: "Spool {{id}}",
    spoolWorkers_one: "{{count}} worker online", spoolWorkers_other: "{{count}} workers online",
  },
  settings: { groupNotify: "Notifications and backups", groupData: "Metadata", groupAccess: "Access and collaborators", groupApp: "Desktop app", groupReplica: "Replica verification",
    replicaTitle: "Omicron fallback accounts",
    replicaHelp: "Optional (up to {{max}} accounts). The coordinator uses them to check Omicron when no worker takes a task. Each check uses up to 4 connections.",
    replicaEmpty: "No fallback accounts. Workers with Omicron access can verify NZBs.",
    replicaAdd: "Add account", replicaEdit: "Edit", replicaCancel: "Cancel", replicaDelete: "Delete",
    replicaDeleteConfirm: "Delete fallback account “{{label}}”?",
    replicaLabel: "Label", replicaLabelPlaceholder: "e.g. Omicron / Easynews",
    replicaHost: "Server (host)", replicaHostPlaceholder: "news.easynews.com",
    replicaPort: "Port", replicaTls: "Use TLS (recommended)",
    replicaUser: "Username", replicaPass: "Password",
    replicaPassKeep: "Saved (leave empty to keep)",
    replicaConnections: "Connections (1–20)",
    replicaTest: "Test connection", replicaTesting: "Testing…",
    replicaTestOk: "Connection and STAT succeeded ({{ms}} ms)",
    replicaSaved: "Account saved",
    replicaDeleted: "Account deleted",
    replicaMaxReached: "Limit of {{max}} accounts reached.",
    replicaConnsShort: "{{n}} conn.",
    tmdb: "TMDB (posters and titles)", tmdbHelp: "With a TMDB API key the panel shows the poster, title, year and synopsis of every film or series. Without a key everything keeps working with the id alone. Each id is requested once and cached.", tmdbKey: "API key (v3) or read access token (v4)", tmdbKeySet: "Saved (type another to change it)", tmdbTest: "Check key", tmdbTested: "The key works", tmdbRemove: "Remove key", tmdbStatus: "{{cached}} titles cached · {{pending}} pending", tmdbErr_invalid_key: "TMDB rejected the key: check it was copied correctly.", tmdbErr_network: "Could not reach TMDB; it will retry by itself.", tmdbOff: "No key: only ids are shown.",
    enroll: "Enrollment tokens", enrollHelp: "Creates a single-use token for a collaborator to connect their app.",
    telegram: "NZB backup on Telegram", telegramHelp: "Every generated NZB is also sent to this group, with the name, size and SHA-256 of each file. Create a bot with @BotFather, add it to the group and paste its token and the group id here.", token: "Bot token", tokenSet: "Saved (type a new one to change it)", chat: "Group or channel id (e.g. -1001234567890 or @channel)", remove: "Remove Telegram", test: "Send test", tested: "Test message sent", stats: "Hourly summary on Telegram", statsHelp: "Every hour on the hour the bot posts the number of contents, the TB uploaded and the ranking's top 3 (with what was gained in the last hour). It uses the bot token above. The topic id is the last number in the link of any message in the topic (t.me/c/…/TOPIC_ID/…); empty = General topic.", statsChat: "Group id (e.g. -1001234567890)", statsTopic: "Topic id (optional)", statsSend: "Send now", statsSent: "Summary sent", statsRemove: "Turn summary off", statsNeedsToken: "Save the bot token above first.", version: "Recommended worker version", versionHelp: "Collaborators on an older version will see a notice. Empty = the newest one that has connected.", minVersion: "Minimum required worker version", minVersionHelp: "Workers below this version will not receive new jobs until they update. Empty = no restriction.", save: "Save", saved: "Saved",
    community: "Community in the app", communityOn: "Show the network's activity to collaborators",
    communityHelp: "On the app's Home, each collaborator sees the others by their nick (or “Anonymous”), what is being uploaded, everyone's speed, the ranking and the catalog's progress. Computer names, links and accounts are never shown." },
  dash: {
    workers: "Workers", connected: "connected", available: "Available", resting: "Resting",
    pending: "Pending", active: "Active", completed: "Completed", failed: "Failed", reused: "Reused",
    downloaded: "Downloaded", uploaded: "Published", nzbGenerated: "NZBs generated", nzbImported: "NZBs imported",
    pendingReview: "Matches to review", saved: "Estimated savings", savedHint: "Estimate (not measured): size of content already available",
    queue: "Queue", pause: "Pause queue", resume: "Resume queue", export: "Export metadata",
  },
  queue: {
    running: "Running", paused: "Paused", pause: "Pause jobs", resume: "Resume jobs",
    pausedNotice: "Jobs are paused: nothing new is handed out. Uploads already in progress finish.",
  },
  jobs: {
    import: "Import links", importHelp: "One line per link with every column, in this order (the header is optional). Spaces need no quotes; quote only what contains commas (e.g. \"eng, esp\"). Incomplete lines are not uploaded.", rejectedLine: "Line {{line}}: {{problem}}", problem: { columns: "missing or extra columns (unquoted commas?)", tmdb: "invalid TMDB id", season: "invalid season", episode: "invalid episode", link: "invalid link", priority: "invalid priority (−1000 to 1000)", quality: "quality missing", audio: "audio missing", looks_like_movie: "it has the columns of a film: choose “Films”", looks_like_series: "it has the columns of a series: choose “Series”" },
    priority: "Priority", add: "Add", file: "TXT/CSV file (any size)", removeFile: "Remove", importing: "Importing… part {{done}} of {{total}}", result: "{{added}} added · {{duplicates}} duplicates · {{invalid}} invalid · {{existing}} repeated (go after new content)", repeated: "Repeated", repeatedHint: "This content is already uploaded or uploading: it goes after all new content", bulk: { selected: "{{count}} selected", selectAll: "Select all {{count}} matching the filter", selectPage: "Select page", clear: "Clear selection", deleteConfirm: "Delete {{count}} jobs? Jobs in progress are skipped; published content stays in the catalog.", priorityPrompt: "New priority (−1000 to 1000):", result: "{{done}} done · {{skipped}} skipped (not applicable)" }, page: { range: "{{from}}–{{to}} of {{total}}", of: "Page {{page}} of {{pages}}", perPage: "{{n}} per page", size: "Page size" },
    addLinks: "Add links", searchPlaceholder: "Search by link", round: "Extra round {{n}} of 3", roundHint: "It failed several times: it was queued again once everything else was done.", title: "Content", openLink: "Open link", editMeta: "Edit data", added: "Added {{when}}", delayed: "Retries {{when}}", delayedHint: "The link is confirmed down: the worker asked to wait before trying it again.",
    filter: "Filter", all: "All", link: "Link", state: "State", attempts: "Attempts", progress: "Progress",
    actions: "Actions", cancel: "Cancel", retry: "Retry", nzb: "NZB", empty: "No jobs.",
    delete: "Delete", deleteConfirm: "Delete this job from the list? Anything already published stays in the catalog (delete it there if needed) and the link can be imported again.",
  },
  workers: {
    enroll: "Enroll a worker", label: "Name/label", hours: "Valid for (hours)", create: "Create token",
    tokenOnce: "Copy it now: it will not be shown again. Expires in {{hours}} h and works once.",
    invite: "Invite a collaborator", uploadingNow: "Uploading", idle: "No job right now", speed: "Speed", totals: "{{done}} published · {{failed}} failed · {{up}} uploaded", device: "Computer", anonymous: "No nick", seen: "seen {{when}}",
    name: "Name", status: "Status", lastSeen: "Last seen", done: "Completed", revoke: "Revoke", revoked: "Revoked", outdated: "Outdated (< v{{min}})", outdatedNotice_one: "{{count}} online collaborator is below v{{min}} and will not receive jobs until updated.", outdatedNotice_other: "{{count}} online collaborators are below v{{min}} and will not receive jobs until updated.", empty: "No workers yet.", nick: "Nick: {{nick}}",
    confirmRevoke: "Revoke this worker? It loses access and its active job goes back to the queue.",
  },
  media: { movies: "Films", series: "Series", all: "All", kind: "Type", movie: "Film", serie: "Series", tmdb_id: "TMDB id", season: "Season", episode: "Episode", quality: "Quality", audio: "Audio", missing: "No data", edit: "Edit", save: "Save", cancel: "Cancel" },
  catalog: {
    searchTitle: "Search title, file or SHA-256", count: "{{count}} titles", files_one: "{{count}} file", files_other: "{{count}} files", episodes_one: "{{count}} episode", episodes_other: "{{count}} episodes", seasons_one: "{{count}} season", seasons_other: "{{count}} seasons", season: "Season {{n}}", unidentified: "Unidentified", noOverview: "No synopsis.", onTmdb: "View on TMDB", filesTitle: "Files", tools: "Tools", anyConfidence: "Any confidence", published: "Published {{when}}", uploadedBy: "uploaded by {{who}}", invite: "invite “{{label}}”", editMeta: "Edit data",
    search: "Search by name or SHA-256", confidence: "Confidence", name: "Name", size: "Size", origin: "Origin",
    download: "Download NZB", confirm: "Confirm", reject: "Reject", importNzb: "Import NZB", shaPrompt: "Verified SHA-256 of the content:",
    reidentify: "Re-identify", history: "Audit log", historyEmpty: "No events recorded yet.", originalLabel: "Original",
    warn: { duration_mismatch: "Duration mismatch", audio_mismatch: "Audio mismatch", latino_audio: "Latin Spanish audio", tmdb_not_found: "TMDB ID not found", episode_unknown: "Unknown episode" },
    matchStatus: { needs_review: "Needs review", unidentified: "Unidentified", skipped: "Skipped" },
    source: { csv: "CSV", tmdbid_tag: "TMDB tag", imdb_tag: "IMDb tag", filename: "Filename", parent_folder: "Folder", container_title: "MKV/MP4 title", manual: "Manual", unidentified: "Unidentified", unidentified_checked: "No match", skipped_non_video: "Non-video" },
    empty: "The catalog is empty.",
    replicaColumn: "Replica",
    anyReplica: "Any replica",
    replicaCheckNow: "Check now",
    replicaQueued: "Verification queued",
    replicaCoordinator: "Coordinator", replicaReports_one: "{{count}} check", replicaReports_other: "{{count}} checks",
    replicaSegments: "{{present}} of {{total}} segments",
    replica: {
      verified: "✓ Verified",
      pending: "Pending",
      incomplete: "Incomplete {{present}} of {{total}}",
      incompleteShort: "Incomplete",
      corrupt: "Corrupt",
      unavailable: "Unavailable",
      unchecked: "Unchecked",
      ok: "OK",
      missing: "Missing segments",
    },
    delete: "Delete", deleteConfirm: "Delete “{{name}}” from the catalog? If it was the only file of its NZB, the NZB is deleted too and the job is marked failed so it can be retried.",
  },
  externalQueue: {
    counts: { total: "Total", pending: "Pending", stored: "Stored", sending: "Sending", sent: "Sent", failed: "Failed", uncertain: "Unconfirmed" },
    open: "External NZB queue", title: "External NZB queue", help: "The list loads when this panel opens and shows 25 items per page. Paste a JSON array or { items: [...] } with guid, title and media; adding them queues processing.", json: "JSON batch", chooseFile: "Choose JSON", enqueue: "Add to queue", enqueueConfirm: "Queue {{count}} items?", queued: "{{count}} items added to the queue.", name: "Title / GUID", state: "State", attempts: "Attempts", telegram: "Telegram message", error: "Last error", retry: "Retry", retryConfirm: "Retry “{{title}}”?", retryUncertainConfirm: "The previous result may have delivered the NZB. Retrying “{{title}}” could send a duplicate. Continue?", empty: "No items on this page.", previous: "Previous", next: "Next", page: "Page {{page}}",
  },
  search: {
    placeholder: "Name of the authorized content", go: "Search", internal: "Internal catalog", external: "Indexers",
    noIndexers: "No indexers configured (optional). Only the internal catalog is searched.",
    import: "Import for review", imported: "Imported as a probable match: review it in the catalog.",
    warning: "Matching name and size does not prove it is the same file. Nothing is reused without confirmation.",
  },
  states: {
    pending: "pending", assigned: "assigned", running: "running", retrying: "retrying", completed: "completed",
    failed: "failed", cancelled: "cancelled", reused: "reused", paused: "paused",
    available: "available", transferring: "transferring", resting: "resting", outside_schedule: "outside schedule",
    quota_reached: "quota reached", provider_restricted: "restricted by provider", disconnected: "disconnected",
    confirmed: "confirmed", probable: "probable", unverified: "unverified",
    local_generated: "published by workers", indexer: "indexer", manual_import: "imported",
  },
  common: { refresh: "Refresh", error: "Error", lang: "Español" },
};

const saved = (() => {
  try {
    return localStorage.getItem("reborn.lang"); // UI preference only, never secrets
  } catch {
    return null;
  }
})();

i18n.use(initReactI18next).init({
  resources: { es: { translation: es }, en: { translation: en } },
  lng: saved ?? (navigator.language.startsWith("es") ? "es" : "en"),
  fallbackLng: "en",
  interpolation: { escapeValue: false }, // React escapes output
});

export function toggleLanguage() {
  const next = i18n.language === "es" ? "en" : "es";
  i18n.changeLanguage(next);
  try {
    localStorage.setItem("reborn.lang", next);
  } catch {
    /* ignore */
  }
}

export default i18n;
