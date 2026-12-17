#!/bin/sh
# Ensayo de la separación de la base de datos sobre una copia de producción,
# sin parar el coordinador. Corre como root (programado con systemd-run).
#
# 1. Copia coordinator.db con VACUUM INTO al disco del sistema (lee el HDD,
#    no escribe en él).
# 2. Separa la copia con `reborn-coordinator split-copy` (solo en el disco
#    del sistema) y apunta cuánto tarda cada paso.
# 3. Borra las copias y deja el informe en $DIR/informe.txt.
#
# Un vigilante consulta /health cada 5 s; si falla 3 veces seguidas, o la
# presión de IO media de 10 s pasa de $MAX_IO durante 1 minuto, aborta el
# ensayo (el coordinador no se toca).
set -eu
DATA=${DATA:-/hdd/reborn}
DIR=${DIR:-/var/tmp/split-rehearsal}
BIN=${BIN:-$DIR/reborn-coordinator-split}
HEALTH=${HEALTH:-http://127.0.0.1:8080/health}
MAX_IO=${MAX_IO:-97}
REPORT=$DIR/informe.txt

log() { echo "$(date -u +%FT%TZ) $*" >>"$REPORT"; }
io() { awk '/^some/ {sub("avg10=", "", $2); sub("avg300=", "", $4); print "io10=" $2 " io300=" $4}' /proc/pressure/io; }
cleanup() {
  [ -n "${WATCH:-}" ] && kill "$WATCH" 2>/dev/null || true
  rm -f "$DIR"/coordinator.db* "$DIR"/queue.db* "$DIR"/catalog.db* "$DIR"/history.db* "$DIR"/*.splitting*
}
trap cleanup EXIT

mkdir -p "$DIR"
chown reborn "$DIR"
: >"$REPORT"
log "inicio $(io)"

# Vigilante: mata el ensayo (no el coordinador) si producción sufre.
(
  fails=0
  busy=0
  while sleep 5; do
    if curl -s -o /dev/null --max-time 3 "$HEALTH"; then fails=0; else fails=$((fails + 1)); fi
    io10=$(awk '/^some/ {sub("avg10=", "", $2); print int($2)}' /proc/pressure/io)
    if [ "$io10" -ge "$MAX_IO" ]; then busy=$((busy + 1)); else busy=0; fi
    if [ "$fails" -ge 3 ] || [ "$busy" -ge 12 ]; then
      log "ABORTADO por el vigilante: fallos_health=$fails io10_alto=$busy $(io)"
      pkill -f "sqlite3 -readonly $DATA/coordinator.db" || true
      pkill -f "$BIN split-copy" || true
      exit 0
    fi
  done
) &
WATCH=$!

t0=$(date +%s)
runuser -u reborn -- nice -n 19 sqlite3 -readonly "$DATA/coordinator.db" \
  ".timeout 60000" "VACUUM INTO '$DIR/coordinator.db'"
t1=$(date +%s)
log "copia (VACUUM INTO): $((t1 - t0)) s, $(stat -c %s "$DIR/coordinator.db") bytes, $(io)"

runuser -u reborn -- env REBORN_COORD_DATA="$DATA" nice -n 19 "$BIN" split-copy "$DIR/coordinator.db" >>"$REPORT"
t2=$(date +%s)
log "separación (split-copy): $((t2 - t1)) s, $(io)"
for f in queue catalog history; do
  log "$f.db: $(stat -c %s "$DIR/$f.db") bytes"
done
log "fin"
