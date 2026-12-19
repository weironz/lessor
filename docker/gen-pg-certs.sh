#!/bin/sh
# 生成 PostgreSQL 16 TLS 所需的自签名根 CA 与服务端证书。
#
# 用法：
#   sh docker/gen-pg-certs.sh [输出目录] [--force]
#
# 可选环境变量：
#   CERT_DIR      输出目录（默认与脚本同级的 ./certs）
#   EXTRA_SANS    追加到服务端证书 SAN 的条目，逗号分隔
#                 例：EXTRA_SANS="IP:10.0.0.10,DNS:pg-ha.internal"
#   CA_DAYS       CA 证书有效期（天，默认 3650）
#   SERVER_DAYS   服务端证书有效期（天，默认 825）
#   POSTGRES_UID  postgres:16-alpine 容器内 postgres 用户 UID（默认 70）
#   POSTGRES_GID  postgres:16-alpine 容器内 postgres 用户 GID（默认 70）

set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
OUT_DIR="${CERT_DIR:-${SCRIPT_DIR}/certs}"
FORCE=0

for arg in "$@"; do
    case "$arg" in
        --force|-f)
            FORCE=1
            ;;
        --help|-h)
            echo "用法: sh $0 [输出目录] [--force]"
            exit 0
            ;;
        *)
            OUT_DIR="$arg"
            ;;
    esac
done

CA_DAYS="${CA_DAYS:-3650}"
SERVER_DAYS="${SERVER_DAYS:-825}"
POSTGRES_UID="${POSTGRES_UID:-70}"
POSTGRES_GID="${POSTGRES_GID:-70}"

BASE_SANS="DNS:postgres,DNS:localhost,IP:127.0.0.1"
if [ -n "${EXTRA_SANS:-}" ]; then
    ALL_SANS="${BASE_SANS},${EXTRA_SANS}"
else
    ALL_SANS="${BASE_SANS}"
fi

if ! command -v openssl >/dev/null 2>&1; then
    echo "错误: 未找到 openssl，请先安装 openssl。" >&2
    exit 1
fi

if [ "$FORCE" -ne 1 ] && [ -e "${OUT_DIR}/ca.crt" -o -e "${OUT_DIR}/server.crt" -o -e "${OUT_DIR}/server.key" ]; then
    echo "错误: ${OUT_DIR} 中已存在证书文件；如需覆盖请传入 --force。" >&2
    exit 1
fi

mkdir -p "$OUT_DIR"
TMP_DIR=$(mktemp -d)
trap 'rm -rf "$TMP_DIR"' EXIT HUP INT TERM

cat > "${TMP_DIR}/ca.cnf" <<'EOF'
[req]
distinguished_name = dn
x509_extensions = v3_ca
prompt = no

[dn]
CN = Lessor PostgreSQL Internal CA

[v3_ca]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always,issuer
EOF

cat > "${TMP_DIR}/server.cnf" <<EOF
[req]
distinguished_name = dn
prompt = no

[dn]
CN = postgres

[v3_server]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature,keyEncipherment
extendedKeyUsage = serverAuth
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid,issuer
subjectAltName = ${ALL_SANS}
EOF

# 1. 生成自签名根 CA（RSA 4096）
openssl genrsa -out "${OUT_DIR}/ca.key" 4096 >/dev/null 2>&1
chmod 0600 "${OUT_DIR}/ca.key"

openssl req -new -x509 \
    -key "${OUT_DIR}/ca.key" \
    -sha256 \
    -days "$CA_DAYS" \
    -config "${TMP_DIR}/ca.cnf" \
    -out "${OUT_DIR}/ca.crt"
chmod 0644 "${OUT_DIR}/ca.crt"

# 2. 生成 PostgreSQL 服务端私钥与 CSR（RSA 2048）
openssl genrsa -out "${OUT_DIR}/server.key" 2048 >/dev/null 2>&1
chmod 0600 "${OUT_DIR}/server.key"

openssl req -new \
    -key "${OUT_DIR}/server.key" \
    -config "${TMP_DIR}/server.cnf" \
    -out "${TMP_DIR}/server.csr"

# 3. 用自签名 CA 签发带 SAN 的服务端证书
openssl x509 -req \
    -in "${TMP_DIR}/server.csr" \
    -CA "${OUT_DIR}/ca.crt" \
    -CAkey "${OUT_DIR}/ca.key" \
    -CAcreateserial \
    -CAserial "${TMP_DIR}/ca.srl" \
    -out "${OUT_DIR}/server.crt" \
    -days "$SERVER_DAYS" \
    -sha256 \
    -extfile "${TMP_DIR}/server.cnf" \
    -extensions v3_server >/dev/null 2>&1
chmod 0644 "${OUT_DIR}/server.crt"

# 4. 校验签发链
openssl verify -CAfile "${OUT_DIR}/ca.crt" "${OUT_DIR}/server.crt"

# 5. 设置 postgres:16-alpine 要求的私钥属主（uid:gid 70:70）与 0600 权限
if [ "$(id -u)" -eq 0 ]; then
    chown "${POSTGRES_UID}:${POSTGRES_GID}" "${OUT_DIR}/server.key"
    echo "已将 ${OUT_DIR}/server.key 属主设为 ${POSTGRES_UID}:${POSTGRES_GID}（权限 0600）。"
else
    echo "提示: 当前非 root 用户，未修改 server.key 属主。"
    echo "      postgres:16-alpine 要求 server.key 权限为 0600 且属主为 UID ${POSTGRES_UID}，请执行："
    echo "      sudo chown ${POSTGRES_UID}:${POSTGRES_GID} \"${OUT_DIR}/server.key\" && sudo chmod 0600 \"${OUT_DIR}/server.key\""
fi

echo "证书已生成到 ${OUT_DIR}:"
echo "  - CA 证书    : ${OUT_DIR}/ca.crt"
echo "  - CA 私钥    : ${OUT_DIR}/ca.key（请离线妥善保管，无需挂载到容器）"
echo "  - 服务端证书 : ${OUT_DIR}/server.crt（SAN: ${ALL_SANS}）"
echo "  - 服务端私钥 : ${OUT_DIR}/server.key（权限 0600）"
