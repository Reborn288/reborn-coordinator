#!/bin/sh
# Instala en la VPS el primer coordinador que separa la base de datos en
# queue.db, catalog.db y history.db, con vuelta atrás automática.
#
#   sudo sh install-split-release.sh /ruta/reborn-coordinator.new SHA256
#
# - coordinator.db no se copia antes: la separación no cambia sus datos (solo
#   marca su cabecera), así que es la copia de seguridad.
# - Si el coordinador no responde en $WAIT segundos, vuelve solo al binario
#   anterior: aparta los ficheros nuevos y quita la marca de coordinator.db.
# - Los workers aguantan sin coordinador mientras dura su lease (15 min en
#   producción); WAIT se queda por debajo con margen.
set -eu
NEW=$1
SHA=$2
BIN=${BIN:-/opt/reborn/bin/reborn-coordinator}
DATA=${DATA:-/hdd/reborn}
SERVICE=${SERVICE:-reborn-coordinator}
HEALTH=${HEALTH:-http://127.0.0.1:8080/health}
WAIT=${WAIT:-480}

echo "$SHA  $NEW" | sha256sum -c -
[ -f "$DATA/coordinator.db" ] || { echo "no existe $DATA/coordinator.db" >&2; exit 1; }
for f in queue.db catalog.db history.db; do
  [ ! -e "$DATA/$f" ] || { echo "ya existe $DATA/$f: no es el primer arranque separado" >&2; exit 1; }
done
# La versión que tiene ahora coordinator.db es la que hay que devolverle si se
# vuelve atrás (la separación la cambia a 1000). Se apunta junto a la base
# para poder volver atrás a mano más tarde.
LEGACY_VERSION=$(runuser -u reborn -- sqlite3 -readonly "$DATA/coordinator.db" "PRAGMA user_version")
case "$LEGACY_VERSION" in
  ''|*[!0-9]*) echo "no se pudo leer la versión de coordinator.db" >&2; exit 1 ;;
esac
[ "$LEGACY_VERSION" -lt 1000 ] || { echo "coordinator.db ya está separado (versión $LEGACY_VERSION)" >&2; exit 1; }
echo "$LEGACY_VERSION" > "$DATA/coordinator.db.version-before-split"
chown reborn:reborn "$DATA/coordinator.db.version-before-split"
echo "coordinator.db en la versión $LEGACY_VERSION"

rollback() {
  echo "$(date -u +%T) VUELTA ATRÁS"
  systemctl stop "$SERVICE" || true
  cp -a "$BIN.prev" "$BIN"
  aside="$DATA/split-failed-$(date -u +%Y%m%dT%H%M%S)"
  mkdir -p "$aside"
  for f in queue.db catalog.db history.db; do
    for s in "" -wal -shm; do
      if [ -e "$DATA/$f$s" ]; then mv "$DATA/$f$s" "$aside/"; fi
    done
  done
  rm -f "$DATA"/*.splitting "$DATA"/*.splitting-*
  runuser -u reborn -- sqlite3 "$DATA/coordinator.db" "PRAGMA user_version = $LEGACY_VERSION"
  systemctl start "$SERVICE"
  echo "ficheros nuevos apartados en $aside"
  exit 1
}

cp -a "$BIN" "$BIN.prev"
install -m 755 -o root -g root "$NEW" "$BIN.next"
echo "$(date -u +%T) parando $SERVICE"
systemctl stop "$SERVICE"
mv "$BIN.next" "$BIN"
t0=$(date +%s)
systemctl start "$SERVICE"
while :; do
  code=$(curl -s -o /dev/null -w "%{http_code}" --max-time 3 "$HEALTH" || true)
  [ "$code" = 200 ] && break
  if ! systemctl is-active -q "$SERVICE" && [ "$(systemctl show -p NRestarts --value "$SERVICE")" -gt 3 ]; then
    rollback
  fi
  [ $(( $(date +%s) - t0 )) -lt "$WAIT" ] || rollback
  sleep 2
done
echo "$(date -u +%T) responde tras $(( $(date +%s) - t0 )) s"
journalctl -u "$SERVICE" --since "-$(( $(date +%s) - t0 + 5 ))s" --no-pager | grep -E "split|reconcile|listening" | cut -c1-300
ls -l "$DATA"/queue.db "$DATA"/catalog.db "$DATA"/history.db
