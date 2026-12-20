#!/usr/bin/env bash
# Publica una version del agente para el auto-update. Se ejecuta EN el
# servidor (via SSH, sin endpoint publico de subida):
#   subir-version-agente.sh <version> <windows|linux> <ruta-ejecutable>
# Copia el ejecutable a /opt/monitor/agente/versiones/ con nombre
# versionado, calcula su SHA-256 y lo registra en agente_versiones.
set -euo pipefail
VERSION="${1:?uso: subir-version-agente.sh <version> <windows|linux> <ruta-ejecutable>}"
SISTEMA="${2:?uso: subir-version-agente.sh <version> <windows|linux> <ruta-ejecutable>}"
ORIGEN="${3:?uso: subir-version-agente.sh <version> <windows|linux> <ruta-ejecutable>}"
case "$SISTEMA" in
  windows) NOMBRE="farant-agent-${VERSION}.exe" ;;
  linux)   NOMBRE="farant-agent-${VERSION}" ;;
  *) echo "Sistema no valido: $SISTEMA (windows o linux)" >&2; exit 1 ;;
esac
DESTINO_DIR="/opt/monitor/agente/versiones"
DESTINO="${DESTINO_DIR}/${NOMBRE}"
sudo mkdir -p "$DESTINO_DIR"
sudo cp "$ORIGEN" "$DESTINO"
sudo chmod 755 "$DESTINO"
CHECKSUM="$(sha256sum "$DESTINO" | awk '{print $1}')"
TAMANO="$(stat -c %s "$DESTINO")"
sudo -u postgres psql -d monitor -v ON_ERROR_STOP=1 -c "
INSERT INTO agente_versiones (version, sistema, nombre_ejecutable, checksum_sha256, tamano_bytes, ruta, activa, subida_at)
VALUES ('$VERSION', '$SISTEMA', '$NOMBRE', '$CHECKSUM', $TAMANO, '$DESTINO', true, now())
ON CONFLICT (version, sistema) DO UPDATE SET
  nombre_ejecutable = EXCLUDED.nombre_ejecutable,
  checksum_sha256 = EXCLUDED.checksum_sha256,
  tamano_bytes = EXCLUDED.tamano_bytes,
  ruta = EXCLUDED.ruta,
  activa = true,
  subida_at = now();"
echo "Publicada $NOMBRE ($TAMANO bytes) sha256=$CHECKSUM"
