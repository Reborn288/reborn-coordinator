# Despliegue del coordinador

Requisitos: Linux con Docker y un proxy inverso HTTPS (Traefik, Caddy, Nginx;
Dokploy incluye Traefik). Consumo típico: < 50 MB de RAM; el coordinador nunca
transporta contenido.

## Instalación

```sh
git clone <repo> && cd reborn
mkdir -p secrets
openssl rand -base64 24 > secrets/admin_password && chmod 600 secrets/admin_password
docker compose -f deploy/compose.yaml up -d --build
docker compose -f deploy/compose.yaml ps          # healthcheck "healthy"
```

El contenedor escucha en `127.0.0.1:8080`. Publica `https://coord.tu-dominio`
→ `http://127.0.0.1:8080` en tu proxy. Con `REBORN_TRUST_PROXY=true` el
coordinador usa `X-Forwarded-For` para el *rate limiting* (actívalo sólo detrás
del proxy). `REBORN_SECURE_COOKIES=true` exige HTTPS para la sesión admin.

Endurecimiento incluido en `compose.yaml`: usuario no root (distroless
`nonroot`), sistema de archivos de sólo lectura, sin capabilities,
`no-new-privileges`, límites de memoria y procesos, reinicio automático.

### Dokploy

Usa `deploy/compose.dokploy.yaml` (sin puertos publicados; Traefik de Dokploy
enruta por `dokploy-network`):

1. Proyecto nuevo → servicio **Compose** desde el repositorio Git, rama `main`,
   *Compose path* `./deploy/compose.dokploy.yaml`.
2. Pestaña *Environment*: `REBORN_ADMIN_PASSWORD=<contraseña larga aleatoria>`
   (obligatoria; el despliegue falla sin ella). No la guardes en el repositorio.
3. Pestaña *Domains*: tu dominio → servicio `coordinator`, puerto `8080`,
   HTTPS con Let's Encrypt. Si tu Traefik separa entrypoints públicos (p. ej.
   `publicweb`/`publicwebsecure`) de los internos, elige el mismo *custom
   entrypoint* que usan tus otras apps y añade un segundo dominio HTTP en el
   entrypoint público con el middleware `redirect-to-https@file`; si no,
   Traefik responde `404 page not found`.
4. *Deploy*. Dokploy compila la imagen en el servidor (Rust + panel web; la
   primera vez tarda varios minutos).
5. Comprueba `https://<tu-dominio>/healthz` → `ok`.

## Indexadores (opcional)

Monta un JSON con la configuración como secreto y define
`REBORN_INDEXERS_FILE=/run/secrets/indexers`.

## Respaldo de NZB en Telegram (opcional)

En el panel → *Ajustes*: token de un bot (créalo con @BotFather y añádelo al
grupo) e id del grupo o canal (`-100…` o `@canal`). Cada NZB generado se envía
también como documento, con nombre, tamaño y SHA-256 de cada archivo. El
token se guarda en la base de datos del coordinador y el panel nunca lo
devuelve. El envío es en segundo plano con reintentos y no afecta a la
finalización del trabajo; los fallos quedan como eventos `telegram_failed`.
NZB de más de 50 MB (límite de Telegram) se anuncian con un mensaje de texto.
Requiere salida HTTPS hacia `api.telegram.org`.

## Verificación de réplicas Usenet (opcional)

La comprobación de Omicron se activa automáticamente al detectar cuentas
de workers con acceso a ese spool. El panel permite guardar hasta cinco
cuentas de respaldo en *Ajustes → Cuentas Omicron de respaldo*. El
coordinador usa una cuenta reconocida como Omicron si ningún worker toma
la tarea en el primer minuto. Cada comprobación usa hasta cuatro conexiones.

Durante la actualización, la migración programa los NZB existentes para
comprobarlos en Omicron. El coordinador necesita salida NNTP/NNTPS (puerto
563 con TLS recomendado) si se configuran cuentas de respaldo.

Los segmentos que faltan se reintentan a las 3, 6, 12 y 24 horas de la
subida. Si al cerrar esa ventana siguen faltando, el coordinador estima con
los nombres y tamaños del NZB si los volúmenes PAR2 de cada archivo los
cubren (con margen). Si los cubren, el NZB queda verificado y publicado, y
esas pérdidas se recuerdan. Si no los cubren, pasa a «No disponible» y, solo
si viene de un trabajo, se vuelve a subir. Las subidas manuales y de
indexador no se pueden volver a subir. Cuando el mantenimiento diario
encuentra pérdidas nuevas, el NZB sigue publicado y se comprueba entero
antes de decidir.

## Copias de seguridad

Datos en el volumen `coordinator-data` (`/data`): `queue.db`, `catalog.db` e
`history.db` (SQLite WAL, ver «Base de datos en tres ficheros») y `nzb/`. Lo
que no se puede rehacer está en `catalog.db` (y `nzb/`); `queue.db` guarda la
cola y los workers; `history.db` es prescindible.

```sh
# copia consistente en caliente (la imagen no tiene shell: se usa un contenedor auxiliar)
docker run --rm -v reborn_coordinator-data:/data -v "$PWD":/backup alpine \
  sh -c 'apk add --no-cache sqlite >/dev/null && for f in queue catalog history; do sqlite3 /data/$f.db "VACUUM INTO '"'"'/backup/$f.db'"'"'"; done && tar czf /backup/nzb.tgz -C /data nzb'
```

Restauración: detén el servicio, copia `queue.db`, `catalog.db` e `history.db`
y extrae `nzb.tgz` en el volumen, arranca de nuevo.

## Actualización

```sh
git pull && docker compose -f deploy/compose.yaml up -d --build
```

Las migraciones de la base de datos se aplican automáticamente al arrancar
(`rusqlite_migration`). Haz una copia antes de actualizar.

### Sin Docker (binario + systemd)

El coordinador de producción (VPS `reborn-vps`) corre así: binario en
`/usr/local/bin/reborn-coordinator`, servicio `reborn-coordinator` (usuario
`reborn`, datos en `REBORN_COORD_DATA`, variables en
`/etc/reborn/coordinator.env`) y Caddy delante. Para actualizar:

1. Descarga el artefacto `reborn-x86_64-unknown-linux-gnu` del workflow
   *Build artifacts* y comprueba `SHA256SUMS`.
2. Sube el binario como `reborn-coordinator.new`.
3. Para el servicio, copia `coordinator.db*` a una carpeta de respaldo y
   guarda el binario anterior como `reborn-coordinator.prev`.
4. Instala el nuevo, arranca y revisa `journalctl -u reborn-coordinator`
   (debe decir `Database migrated to version N` y `coordinator listening`).

Vuelta atrás: para el servicio, restaura `reborn-coordinator.prev` y la copia
de la base de datos (una migración nueva no se deshace con el binario viejo).

## Base de datos en tres ficheros

Desde la release que sigue a la 0.1.53 el coordinador guarda sus datos en tres
ficheros SQLite en `REBORN_COORD_DATA`:

| Fichero | Contenido |
|---|---|
| `queue.db` | jobs, asignaciones, workers, tokens, ajustes, claves de API, réplicas, qué job produjo cada NZB (`job_nzbs`) y recibos de las subidas manuales |
| `catalog.db` | NZB, ficheros del catálogo, metadatos TMDB, géneros e historial del catálogo; no guarda ids de la cola, así que una subida manual y una de «Colaborar» quedan iguales |
| `history.db` | eventos, informes de enlace caído y de réplicas, muestras de velocidad, descargas y uso de claves; se poda solo |

**Primer arranque.** Si solo existe `coordinator.db`, el coordinador lo separa
antes de escuchar: copia sus tablas a ficheros temporales y los renombra al
terminar. No cambia los datos de `coordinator.db`; solo pone su
`user_version` a 1000, para que un coordinador anterior se niegue a arrancar
con ese fichero desfasado. Los comandos (`reset-unavailable`, `import-meta`,
`external-nzb`) no separan nunca: hay que arrancar el servidor antes.

**Instalación en la VPS.** El auto-update instalaría la release él solo, así
que se instala a mano en cuanto se publica (un binario igual o anterior no se
vuelve a instalar) con `deploy/vps/install-split-release.sh`:

```sh
sudo sh install-split-release.sh /ruta/reborn-coordinator.new <sha256>
```

Comprueba el SHA, para el servicio, instala, arranca y espera a que responda.
Si no responde en 8 minutos (los workers aguantan 15 sin coordinador), vuelve
solo al binario anterior. No hace falta copiar `coordinator.db` antes: la
separación no lo modifica, así que es la copia de seguridad.

Antes, hay que instalar los scripts que leen la base fuera del coordinador.
Funcionan con las dos disposiciones:

- `deploy/vps/reborn-content-export` → `/usr/local/sbin/reborn-content-export`
  (copia nocturna del homeserver);
- `deploy/export-workers.sh` de `reborn-requests` (lee los workers de
  `queue.db`).

**Volver atrás más tarde** pierde lo que pasó desde la separación (`coordinator.db`
se quedó como estaba en ese momento). Si aun así hace falta: para el servicio,
reinstala `reborn-coordinator.prev`, aparta `queue.db`, `catalog.db` e
`history.db` (con sus `-wal`/`-shm`) y devuelve a `coordinator.db` la versión
que tenía, que el script de instalación apunta en
`coordinator.db.version-before-split`:
`sqlite3 coordinator.db "PRAGMA user_version = $(cat coordinator.db.version-before-split)"`.

**Escrituras entre ficheros.** Una transacción que toca dos ficheros es atómica
en cada uno pero no entre ellos. Al arrancar, el coordinador repara lo que un
corte pudo dejar a medias en los últimos dos días (`reconcile` en el log).

**Catálogo más ligero (0.1.55).** Unos minutos después de arrancar, el
coordinador adelgaza `catalog.db` en segundo plano, por tandas de 2000 filas
con pausas, sin parar el servicio:

- el historial de identificación (`catalog_events`) pasa a `history.db`. Al
  arrancar solo se renombra la tabla vieja a `catalog_events_old` y se crea la
  nueva, así que los eventos nuevos van ya a `history.db`. Mientras dura el
  traslado, el panel lee las dos;
- la ficha técnica de cada fichero (`media_info_json`) se guarda sin campos
  vacíos. Se lee igual que antes.

El log dice cuándo termina cada parte («slim: …»). El espacio liberado se
reutiliza, pero el fichero no encoge hasta que se compacta (`VACUUM`), que es
un paso aparte y planificado.

### Índice de búsqueda del catálogo

El arranque actualiza `catalog.db` de la versión 2 a la 3 y crea el índice
FTS5 vacío. A partir de los cinco minutos, tras las tareas de compactación,
el coordinador rellena el índice en tandas de 2.000 filas con pausas de 300 ms.
Las búsquedas usan el recorrido de siempre hasta que el log indique
`catalog search index ready`. Un reinicio reanuda el rellenado desde el
último lote que se guardó.

Para volver a 0.1.55, comprueba que `.prev` contiene ese binario y que
`catalog.db` está en la versión 3. Con el servicio parado, ejecuta
`deploy/vps/rollback-catalog-search.sql` sobre `catalog.db` para borrar el
índice y su cursor y devolver el catálogo a la versión 2. La 0.1.55
rechaza el catálogo mientras siga en la versión 3. Ejecuta estos comandos
como root en la VPS desde el directorio que contiene el script.

```sh
/opt/reborn/bin/reborn-coordinator.prev --version
runuser -u reborn -- sqlite3 -readonly /hdd/reborn/catalog.db 'PRAGMA user_version'
systemctl stop reborn-coordinator
runuser -u reborn -- sqlite3 -bail /hdd/reborn/catalog.db < rollback-catalog-search.sql &&
  cp -a /opt/reborn/bin/reborn-coordinator.prev /opt/reborn/bin/reborn-coordinator &&
  systemctl start reborn-coordinator
curl -fsS http://127.0.0.1:8080/healthz
```

La reversión conserva las publicaciones y los tres ficheros separados.
Si la release ya está disponible para el autoactualizador, desactívalo
antes de arrancar la 0.1.55 mediante `REBORN_COORDINATOR_AUTO_UPDATE=false`
en la configuración del servicio para evitar que vuelva a instalarla.

### Filtros del catálogo para uploaders

La 0.1.59 actualiza `catalog.db` de la versión 3 a la 4 y crea la tabla
`catalog_facets` vacía, con una fila por versión (NZB) con su resolución,
fuente, HDR, códecs, idiomas, tamaño y estado. Tras el índice de búsqueda,
el coordinador la rellena en tandas de 500 versiones con pausas de 300 ms y
luego mantiene al día cada 10 s lo que cambie en el catálogo. Un reinicio
reanuda el relleno. Mientras dura, la pestaña «Catálogo» de la app avisa de
que los filtros de calidad aún no incluyen todo. Con una copia de la base
real (282.000 versiones) el relleno completo tarda unos 9 s en un SSD.

Para volver a 0.1.58, con el servicio parado, ejecuta
`deploy/vps/rollback-uploader-catalog.sql` sobre `catalog.db` (borra las
tres tablas y devuelve el catálogo a la versión 3) y restaura `.prev`:

```sh
/opt/reborn/bin/reborn-coordinator.prev --version
systemctl stop reborn-coordinator
runuser -u reborn -- sqlite3 -bail /hdd/reborn/catalog.db < rollback-uploader-catalog.sql &&
  cp -a /opt/reborn/bin/reborn-coordinator.prev /opt/reborn/bin/reborn-coordinator &&
  systemctl start reborn-coordinator
curl -fsS http://127.0.0.1:8080/healthz
```

La 0.1.60 pasa `catalog.db` a la versión 5: vacía `catalog_facets` para
que el relleno las vuelva a calcular (`(R)` y `(RM)` cuentan como Remux y
los códecs ya no aparecen como idiomas). La estructura no cambia: para volver
a la 0.1.59 basta con `PRAGMA user_version = 4` sobre `catalog.db` con el
servicio parado y restaurar `.prev`; para la 0.1.58, el script anterior.

### Informes de enlaces confirmados como caídos

La retención de `history.db` borra por tandas los informes de un trabajo
`failed` con el marcador de enlace caído cuando han pasado más de 48 horas
desde su último informe y carece de asignaciones activas. La primera pasada
de mantenimiento empieza diez minutos después del arranque. El log
`retention: pruned history` registra las filas borradas de
`job_unavailable_reports` en la pasada, con el límite habitual de 200.000
filas más el final de la última tanda.

El panel sigue reconociendo el trabajo por el marcador. «Reiniciar enlaces
caídos» limpia los informes que queden, el error, el retraso y los intentos.
SQLite reutiliza las páginas liberadas de `history.db`. La actualización
conserva la versión del esquema, así que el binario 0.1.56 puede abrir las
bases si hay que restaurarlo desde `.prev`.

## Recuperación tras reinicios

Las asignaciones activas siguen en la base de datos; los workers renuevan sus
*leases* al reconectar. Si un worker no vuelve, su *lease* caduca (300 s por
defecto) y el trabajo vuelve a la cola.

## Servidor con systemd (sin Docker)

Binario `reborn-coordinator` de las releases (Linux x86_64 o aarch64) en
`/usr/local/bin`, datos en `REBORN_COORD_DATA` y variables en un
`EnvironmentFile` (`/etc/reborn/coordinator.env`). Antes de sustituir el
binario, copia la base de datos con `VACUUM INTO` (segundos y coherente; no uses
`.backup` sobre la base viva):

```sh
sqlite3 /ruta/datos/coordinator.db "VACUUM INTO '/ruta/copias/coordinator.db'"
```

## Actualizaciones

El coordinador comprueba cada 30 minutos el manifiesto firmado
`https://github.com/Reborn288/reborn-coordinator/releases/latest/download/latest.json`
y se actualiza solo (`REBORN_COORDINATOR_AUTO_UPDATE=false` lo desactiva;
`REBORN_UPDATE_URL` apunta a otro manifiesto). Las releases del coordinador
son independientes de las de la herramienta Reborn.
