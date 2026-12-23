# Seguridad y privacidad

## Modelo de amenazas (resumen)

| Activo | Amenaza | Mitigación |
|---|---|---|
| API key AllDebrid, contraseña Usenet | robo desde disco, logs, UI o coordinador | Llavero del SO (`keyring`), nunca en config ni en logs (`Secret`, `redact`), la UI no puede leerlas, el protocolo no las transporta |
| URLs de descarga firmadas | equivalen a credenciales | tratadas como `Secret`; redacción de rutas/queries de toda URL en logs |
| Token del worker | suplantación ante el coordinador | 256 bits aleatorios, sólo su SHA-256 en BD, revocable |
| Lease token | worker caducado publicando/completando | fencing: assignment + hash del token + estado activo + no caducado, en la misma transacción |
| API pública (`/api`, `/api/v1/public/catalog/*`) | rastreo masivo del catálogo, abuso por un servicio | clave obligatoria por servicio (`rbk_…`, 256 bits, sólo su SHA-256 en BD, revocable y rotable desde el panel), ámbito (buscar/listar, descargar), límite por minuto y descargas por día por clave; sin clave válida, límite por IP |
| Panel admin | fuerza bruta, CSRF, XSS | 5 intentos/15 min por IP, cookie HttpOnly SameSite=Strict, cabecera CSRF obligatoria en escrituras, React escapa la salida, CSP estricta |
| Interfaz web del worker | acceso por red, fuerza bruta, CSRF y DNS rebinding | loopback por defecto, contraseña obligatoria fuera de loopback, sesiones con caducidad, validación de `Host` y `Origin`, y cabecera CSRF para todos los POST |
| Worker | coordinador malicioso | el protocolo sólo transporta enlaces y límites recomendados (sólo pueden bajar los locales); no hay comandos, rutas ni credenciales; consentimiento explícito y abandono en cualquier momento |
| Red interna del usuario | SSRF mediante URLs de terceros | validación de esquema, credenciales en URL, IPs privadas/loopback/link-local/CGNAT/mapeadas, resolución DNS filtrada, cada redirección revalidada, sin HTTPS→HTTP |
| NNTP | inyección de cabeceras | validación de From/Subject/Newsgroups/Message-ID (sin CR/LF/NUL ni controles), nombres yEnc validados |
| NZB/XML de terceros | XXE, entidades, tamaño | sin DTD interna, sólo entidades predefinidas, límites de tamaño y de número de archivos/segmentos |
| Sistema de archivos | path traversal | nombres saneados; la restauración confina rutas al directorio destino; IDs de NZB generados por el servidor y validados |
| TLS | MITM | validación siempre activa (almacén del SO o CA privada explícita); NNTP en claro sólo a loopback salvo opción explícita y avisada |

## Credenciales del worker

Orden de búsqueda: variables de entorno `REBORN_*` / `REBORN_*_FILE`
(despliegues sin escritorio) → sesión en memoria → llavero del SO.
Sin llavero, las cuentas se configuran mediante variables o archivos de
secretos. Al registrar un worker desde la CLI, `reborn coordinator join`
guarda la credencial emitida en `coordinator.token` junto a `worker.json`,
con permisos `0600` en Unix. Su lectura requiere configurar
`REBORN_COORDINATOR_TOKEN_FILE` con la ruta del archivo.

Nombres: `alldebrid.api_key`, `usenet.<perfil>.password`, `coordinator.token`.

## Interfaz web del worker

`reborn web` escucha en `127.0.0.1:8484` por defecto. Sin contraseña,
los usuarios y procesos con acceso al puerto local pueden manejar ese worker.
Usa `ssh -L 8484:localhost:8484 mi-nas` para acceder desde otro equipo sin
abrir el puerto del worker. Para exponer la interfaz, configura
`--password-file` o `REBORN_WEB_PASSWORD_FILE`, limita el acceso directo al
puerto HTTP y usa un proxy inverso con TLS.

La sesión y el token CSRF se generan al azar y caducan en memoria. El
navegador recibe una cookie `HttpOnly; SameSite=Strict; Path=/`. El servidor
añade `Secure` con `--secure-cookie` o cuando el proxy informa
`X-Forwarded-Proto: https`. Usa un proxy de confianza que reemplace esa
cabecera, preserve `Host` y reenvíe `Origin`. Autoriza los nombres externos
con `--allowed-host`. Los intentos fallidos de login se limitan por la IP
de la conexión TCP, por lo que varios clientes del mismo proxy comparten
el límite. Los valores de contraseña y CSRF se comprueban en tiempo
constante. Son obligatorios `Host` válido para llegar al servidor, origen
coincidente cuando está presente y CSRF para cualquier POST, incluido el
login. La CSP restringe scripts y conexiones al mismo origen.

Con un llavero disponible, las claves de cuenta introducidas por la web
se guardan en él. En equipos sin llavero, el asistente indica las variables
`REBORN_*_FILE`, incluido el token de un worker ya registrado. La API sólo
devuelve el estado de configuración y los resultados de comprobación.
`worker.json` contiene los ajustes y perfiles sin sus contraseñas, tokens ni
API keys. Un usuario con sesión puede cambiar cuentas, límites y
colaboración. Todas las sesiones tienen esos permisos.

## Credenciales del coordinador

- Contraseña admin: `REBORN_ADMIN_PASSWORD_FILE` (secreto Docker). Sólo vive en
  memoria (SHA-256 con sal aleatoria por proceso; comparación en tiempo constante).
- Indexadores: `REBORN_INDEXERS_FILE` (JSON en un secreto montado), fuera de la
  base de datos; las URLs de NZB (contienen la API key) nunca salen del servidor.
- Tokens de enrollment de un solo uso con caducidad.

## Logs

Nunca se registran contraseñas, API keys, tokens, URLs firmadas ni cabeceras
de autorización. `reborn_core::redact` elimina rutas y queries de URLs,
pares `apikey=`, `token=`, `password=`…, valores tras `Bearer`/`Basic` y
`AUTHINFO PASS`. Los errores de proveedores se redactan antes de mostrarse o
enviarse al coordinador.

## Repositorio

- `.gitignore` excluye `.env*`, claves, BD, NZB, manifiestos y datos.
- `.env.example` sólo con valores ficticios.
- Hook `pre-commit` con gitleaks y job de CI; `cargo-deny` (licencias,
  avisos RUSTSEC, fuentes, crates prohibidos).

## Revisión independiente (2026-11-29)

Revisión de sólo lectura de coordinador, SSRF, motor, secretos y modo
coordinado. Sin hallazgos críticos ni altos (inyección SQL, autorización,
SSRF, TLS e inyección de cabeceras resistieron). Corregidos, con pruebas de
regresión:

| # | Gravedad | Problema | Corrección |
|---|---|---|---|
| 1 | Media | Un worker podía seguir publicando tras caducar o revocarse su lease (timeouts de heartbeat largos, comparación de relojes) | Plazo del lease con reloj monotónico local, timeout de heartbeat menor que el lease restante, parada inmediata ante 401 |
| 2 | Media | `/worker/complete` leía hasta 128 MB antes de autenticar | Autenticación en middleware antes de leer el cuerpo + máximo 4 envíos simultáneos |
| 3 | Media | Con `trust_proxy`, la entrada izquierda de `X-Forwarded-For` (controlada por el cliente) permitía saltarse el bloqueo de login | Se usa la entrada derecha (la del proxy propio) + límite global de 50 fallos/15 min |
| 4 | Baja/Media | Un error de la BD de checkpoints dejaba tareas de publicación en segundo plano | Cancelación + espera de todas las tareas; abortado al soltar el futuro |
| 5 | Baja | Revocar un worker en su último intento dejaba el trabajo atascado en `retrying` | Pasa a `failed` si no quedan intentos |
| 6 | Baja | Un rechazo 441 con texto «duplicate» se contaba como publicado sin comprobarlo | Se exige `STAT` = 223 antes de confirmar |
| — | — | `REBORN_LEASE_SECS` no se validaba frente al heartbeat | Se exige lease ≥ 3 × heartbeat |
| — | — | `SourceChanged` fallaba igual en cada reintento | Recuperación controlada automática (una vez) con IDs nuevos |

## Límites conocidos

- Nombres aleatorios ocultan el nombre, no el contenido (no se cifra en el MVP).
- El remitente y el dominio del Message-ID son aleatorios por trabajo (D32),
  así que las subidas no comparten una marca común; el proveedor de Usenet sí
  sabe qué cuenta publica cada artículo (añade sus propias cabeceras).
- Con la comunidad activada (D31, por defecto), cada colaborador ve el apodo
  de los demás, lo que suben (nombre del archivo principal) y lo subido; nunca
  nombres de equipo, ids, enlaces ni cuentas. El apodo lo elige cada uno y
  puede no ponerlo. Cualquiera puede usar el mismo apodo que otro (no es una
  identidad verificada). El administrador lo apaga en Ajustes.
- La sesión del panel no caduca mientras se use (400 días desde la última
  visita, el máximo de los navegadores): quien use ese navegador entra sin
  contraseña. Se cierra al salir, y en todos los navegadores al cambiar
  `REBORN_ADMIN_PASSWORD` y reiniciar: lo guardado de cada sesión depende de
  la contraseña, que no se guarda.
- El manifiesto privado contiene los nombres originales: debe protegerse.
- El coordinador no implementa TLS propio: debe ir detrás de un proxy HTTPS.
- Ver casos de duplicado residuales en docs/architecture.md.

## API pública y claves por servicio

`GET /api` (Newznab) y `GET /api/v1/public/catalog/{recent,new,popular}`
sólo responden con una clave creada en el panel (pestaña **API**), una por
servicio: `apikey=CLAVE` en la consulta o cabecera `X-Api-Key: CLAVE`. Los
enlaces de descarga de los resultados Newznab llevan la clave de quien
buscó.

- La clave se muestra una sola vez al crearla o rotarla; en la base sólo se
  guarda su SHA-256 y un prefijo de 8 caracteres para reconocerla.
- Errores Newznab: sin clave o desconocida `100`, desactivada `101`, sin
  permiso `102`, límite por minuto `500` y descargas del día `501` (estos dos
  con HTTP 429 y `Retry-After`). En las listas: 401 `api_key_required` /
  `api_key_invalid`, 403 `api_key_disabled` / `api_key_forbidden`, 429.
- Límite por clave: 120 peticiones/min por defecto (configurable de 1 a
  600) y, opcionalmente, descargas de NZB por día UTC. Las peticiones sin
  clave válida cuentan contra un límite por IP de 120/min.
- Todos los límites por minuto (por clave, por IP sin clave y el global de
  600/min por IP en todas las rutas) son cubos de fichas: como mucho una
  sexta parte de golpe (20 de 120, 100 de 600) y luego el ritmo constante
  (2/s y 10/s). Antes eran ventanas fijas de un minuto, que dejaban pasar
  todo el minuto en un segundo (y el doble en el cambio de minuto).
- IPv6 cuenta por /64. `X-Forwarded-For` (con `REBORN_TRUST_PROXY`) solo se
  acepta si la conexión viene de loopback o de una red privada (el proxy).
- Uso por clave y día UTC (búsquedas, páginas de listas, descargas y
  rechazos por límite), última vez, última IP y `User-Agent`. Se cuenta en
  memoria y se escribe cada minuto (y antes de que el panel lo lea): un
  reinicio puede perder como mucho el último minuto. Se guardan 90 días.
- "Populares" sigue contando como mucho una descarga por IP, NZB y día.
