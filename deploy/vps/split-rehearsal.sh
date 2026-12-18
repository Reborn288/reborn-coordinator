#!/bin/sh
# Ensayo de la separación de la base de datos sobre una copia de producción,
# sin parar el coordinador. Corre como root (programado con systemd-run).
#
# 1. Copia coordinator.db al disco del sistema (lee el HDD, no escribe en él):
#    - si existe la foto horaria de fs-maint ($SNAPSHOT, hecha con la API de
#      backup de SQLite cada hora a las :20) y tiene menos de 2 h, copia esa
#      foto con cp: lectura secuencial y sin abrir la base viva, así que el WAL
#      de producción no crece;
#    - si no, VACUUM INTO de la base viva (solo de madrugada).
# 2. Separa la copia con `reborn-coordinator split-copy` (solo en el disco
#    del sistema) y apunta cuánto tarda cada paso.
# 3. Borra las copias y deja el informe en $DIR/informe.txt.
#
# Un vigilante revisa producción cada 5 s y aborta el ensayo (el coordinador
# no se toca) si:
# - /health falla 3 veces seguidas;
# - la presión de IO media de 10 s pasa de $MAX_IO durante 1 minuto;
# - el WAL de producción pasa de $MAX_WAL_MB: la copia mantiene abierta una
#   lectura y SQLite no puede reiniciarlo, y un WAL grande hace lentas las
#   búsquedas (de día llegó a 1 GB y la búsqueda por texto tardaba 51 s);
# - la copia tarda más de $MAX_COPY_SECS (de noche tarda menos de 2 min).
#
# Con VACUUM INTO, solo de madrugada: de día fue unas 12 veces más lenta y
# frenó las búsquedas. Con la foto horaria vale cualquier hora, salvo mientras
# fs-maint la está haciendo (el script se niega).
set -eu
DATA=${DATA:-/hdd/reborn}
DIR=${DIR:-/var/tmp/split-rehearsal}
BIN=${BIN:-$DIR/reborn-coordinator-split}
HEALTH=${HEALTH:-http://127.0.0.1:8080/health}
MAX_IO=${MAX_IO:-97}
MAX_WAL_MB=${MAX_WAL_MB:-256}
MAX_COPY_SECS=${MAX_COPY_SECS:-300}
SNAPSHOT=${SNAPSHOT:-/hdd/.db-snapshots/reborn/coordinator.db}
REPORT=$DIR/informe.txt

log() { echo "$(date -u +%FT%TZ) $*" >>"$REPORT"; }
io() { awk '/^some/ {sub("avg10=", "", $2); sub("avg300=", "", $4); print "io10=" $2 " io300=" $4}' /proc/pressure/io; }
cleanup() {
  [ -n "${WATCH:-}" ] && kill "$WATCH" 2>/dev/null || true
  rm -f "$DIR"/coordinator.db* "$DIR"/queue.db* "$DIR"/catalog.db* "$DIR"/history.db* "$DIR"/*.splitting*
}
trap cleanup EXIT
# systemctl stop manda TERM: sin esto sh sale sin pasar por EXIT y la copia
# se queda en el disco.
trap 'log "parado desde fuera"; exit 1' INT TERM HUP

mkdir -p "$DIR"
chown reborn "$DIR"
: >"$REPORT"
log "inicio $(io)"
if systemctl is-active -q fs-maint.service; then
  log "fs-maint está haciendo la copia horaria: prueba cuando acabe"
  exit 1
fi

# Vigilante: mata el ensayo (no el coordinador) si producción sufre.
(
  fails=0
  busy=0
  started=$(date +%s)
  while sleep 5; do
    if curl -s -o /dev/null --max-time 3 "$HEALTH"; then fails=0; else fails=$((fails + 1)); fi
    io10=$(awk '/^some/ {sub("avg10=", "", $2); print int($2)}' /proc/pressure/io)
    if [ "$io10" -ge "$MAX_IO" ]; then busy=$((busy + 1)); else busy=0; fi
    wal_mb=$(($(stat -c %s "$DATA/coordinator.db-wal" 2>/dev/null || echo 0) / 1048576))
    copying=0
    if pgrep -f "sqlite3 -readonly $DATA/coordinator.db" >/dev/null || pgrep -f "cp $SNAPSHOT" >/dev/null; then
      copying=$(($(date +%s) - started))
    fi
    if [ "$fails" -ge 3 ] || [ "$busy" -ge 12 ] || [ "$wal_mb" -gt "$MAX_WAL_MB" ] || [ "$copying" -gt "$MAX_COPY_SECS" ]; then
      log "ABORTADO por el vigilante: fallos_health=$fails io10_alto=$busy wal=${wal_mb}MB copia=${copying}s $(io)"
      pkill -f "sqlite3 -readonly $DATA/coordinator.db" || true
      pkill -f "cp $SNAPSHOT" || true
      pkill -f "$BIN split-copy" || true
      exit 0
    fi
  done
) &
WATCH=$!

t0=$(date +%s)
if [ -f "$SNAPSHOT" ] && [ $((t0 - $(stat -c %Y "$SNAPSHOT"))) -lt 7200 ]; then
  how="foto horaria de $(date -u -d "@$(stat -c %Y "$SNAPSHOT")" +%H:%M) UTC"
  nice -n 19 cp "$SNAPSHOT" "$DIR/coordinator.db"
  chown reborn "$DIR/coordinator.db"
else
  how="VACUUM INTO"
  runuser -u reborn -- nice -n 19 sqlite3 -readonly "$DATA/coordinator.db" \
    ".timeout 60000" "VACUUM INTO '$DIR/coordinator.db'"
fi
t1=$(date +%s)
log "copia ($how): $((t1 - t0)) s, $(stat -c %s "$DIR/coordinator.db") bytes, $(io)"

runuser -u reborn -- env REBORN_COORD_DATA="$DATA" nice -n 19 "$BIN" split-copy "$DIR/coordinator.db" >>"$REPORT"
t2=$(date +%s)
log "separación (split-copy): $((t2 - t1)) s, $(io)"
for f in queue catalog history; do
  log "$f.db: $(stat -c %s "$DIR/$f.db") bytes"
done
log "fin"
