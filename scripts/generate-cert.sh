#!/usr/bin/env bash
# Generate a private CA and a TLS server certificate for cam-recorder.
# Usage: ./scripts/generate-cert.sh [OUTPUT_DIR] [EXTRA_HOSTNAME...]
set -euo pipefail

OUT_DIR="${1:-certs}"
shift || true
HOSTS=(localhost 127.0.0.1 "$@")

mkdir -p "$OUT_DIR"
chmod 700 "$OUT_DIR"

ca_key="$OUT_DIR/ca-key.pem"
ca_cert="$OUT_DIR/ca.pem"
srv_key="$OUT_DIR/server-key.pem"
srv_csr="$OUT_DIR/server.csr"
srv_cert="$OUT_DIR/server.pem"
srv_ext="$OUT_DIR/server.ext"

# Build SAN extension list.
san="subjectAltName="
first=1
for h in "${HOSTS[@]}"; do
  if [[ "$h" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    entry="IP:$h"
  else
    entry="DNS:$h"
  fi
  if (( first )); then san+="$entry"; first=0; else san+=",$entry"; fi
done

openssl req -x509 -newkey rsa:3072 -nodes -days 3650 \
  -keyout "$ca_key" -out "$ca_cert" -subj "/CN=cam-recorder-local-CA" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign"

openssl req -newkey rsa:3072 -nodes \
  -keyout "$srv_key" -out "$srv_csr" -subj "/CN=cam-recorder"

cat >"$srv_ext" <<EOF
$san
basicConstraints=CA:FALSE
keyUsage=digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
EOF

openssl x509 -req -in "$srv_csr" -CA "$ca_cert" -CAkey "$ca_key" \
  -CAcreateserial -out "$srv_cert" -days 3650 -extfile "$srv_ext"

chmod 600 "$ca_key" "$srv_key"
rm -f "$srv_csr" "$srv_ext"

echo "Generated:"
echo "  CA certificate : $ca_cert  (trust this in your browser/client)"
echo "  Server cert    : $srv_cert"
echo "  Server key     : $srv_key  (chmod 600)"
echo "SANs: ${san#subjectAltName=}"
