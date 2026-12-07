#!/usr/bin/env bash
# Regenerates the post-quantum (ML-DSA) test PKI. Requires OpenSSL 3.5 or newer.
#
# All keys are ML-DSA-87, as required by CNSA 2.0.
#
# Private keys are written in the seed-only PKCS#8 format, which is what cert-manager produces.
set -euo pipefail
cd "$(dirname "$0")"

openssl=${OPENSSL:-openssl}
days=36500
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

genkey() {
    "$openssl" genpkey -algorithm "$1" -provparam ml-dsa.output_formats=seed-only -out "$2"
}

genkey ML-DSA-87 ca-key.pem
"$openssl" req -x509 -key ca-key.pem -out ca.cer -days "$days" -subj "/CN=Post-Quantum Test CA" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign"

leaf() {
    local name=$1 dns=$2 alg=$3 eku=$4
    genkey "$alg" "$name-key.pem"
    "$openssl" req -new -key "$name-key.pem" -out "$tmp/$name.csr" -subj "/CN=$dns"
    "$openssl" x509 -req -in "$tmp/$name.csr" -CA ca.cer -CAkey ca-key.pem -set_serial "0x$(xxd -l 16 -p /dev/urandom)" \
        -days "$days" -out "$name.cer" -extfile <(printf '%s\n' \
            "basicConstraints=critical,CA:FALSE" \
            "keyUsage=critical,digitalSignature" \
            "extendedKeyUsage=$eku" \
            "subjectAltName=DNS:$dns")
}

leaf server localhost ML-DSA-87 serverAuth
leaf client client ML-DSA-87 clientAuth

# The CA key isn't needed by the tests.
rm ca-key.pem
