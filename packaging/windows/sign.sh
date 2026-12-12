#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Authenticode-sign one Windows file in place, with an RFC 3161 timestamp.
# build-installer.sh calls it for the staged executables and passes it to
# Tauri as bundle.windows.signCommand for the app, uninstaller and setup.
# Configuration comes only from the environment (see SIGNING.md):
#
#   AUDIVANE_SIGNER unset   do nothing (unsigned build)
#   AUDIVANE_SIGNER=osslsigncode
#     AUDIVANE_SIGN_TIMESTAMP_URL   RFC 3161 server of the certificate's CA
#     either a PKCS#11 token (EV certificate on a hardware token or cloud HSM):
#       AUDIVANE_SIGN_PKCS11_MODULE   PKCS#11 module (.so)
#       AUDIVANE_SIGN_KEY             pkcs11: URI of the private key
#       AUDIVANE_SIGN_CERT            certificate chain (PEM)
#     or a PKCS#12 file:
#       AUDIVANE_SIGN_PFX
#     AUDIVANE_SIGN_PASSWORD_FILE   optional token PIN or PFX password file
#   AUDIVANE_SIGNER=trusted-signing   Azure Trusted Signing through jsign
#     AUDIVANE_TRUSTED_SIGNING_ENDPOINT   region host, e.g. weu.codesigning.azure.net
#     AUDIVANE_TRUSTED_SIGNING_ACCOUNT    signing account name
#     AUDIVANE_TRUSTED_SIGNING_PROFILE    certificate profile name
#     AUDIVANE_TRUSTED_SIGNING_TOKEN_FILE optional access token file; default `az`
#     AUDIVANE_SIGN_TIMESTAMP_URL         default http://timestamp.acs.microsoft.com
#
# A configured signer that fails stops the build.
set -euo pipefail

[ "$#" -eq 1 ] || { echo "usage: $0 <file>" >&2; exit 2; }
file=$1
[ -f "$file" ] || { echo "sign.sh: no such file: $file" >&2; exit 2; }
need() { [ -n "${!1:-}" ] || { echo "sign.sh: set $1 (see packaging/windows/SIGNING.md)" >&2; exit 2; }; }

case "${AUDIVANE_SIGNER:-}" in
  "")
    exit 0
    ;;
  osslsigncode)
    need AUDIVANE_SIGN_TIMESTAMP_URL
    args=(sign -h sha256 -n "Audivane DSP" -ts "$AUDIVANE_SIGN_TIMESTAMP_URL")
    if [ -n "${AUDIVANE_SIGN_PFX:-}" ]; then
      args+=(-pkcs12 "$AUDIVANE_SIGN_PFX")
    else
      need AUDIVANE_SIGN_PKCS11_MODULE
      need AUDIVANE_SIGN_KEY
      need AUDIVANE_SIGN_CERT
      args+=(-pkcs11module "$AUDIVANE_SIGN_PKCS11_MODULE" -key "$AUDIVANE_SIGN_KEY" -certs "$AUDIVANE_SIGN_CERT")
    fi
    if [ -n "${AUDIVANE_SIGN_PASSWORD_FILE:-}" ]; then
      args+=(-readpass "$AUDIVANE_SIGN_PASSWORD_FILE")
    fi
    signed=$(mktemp "$file.XXXXXX")
    trap 'rm -f -- "$signed"' EXIT
    rm -f -- "$signed"
    osslsigncode "${args[@]}" -in "$file" -out "$signed" >&2
    mv -f -- "$signed" "$file"
    ;;
  trusted-signing)
    need AUDIVANE_TRUSTED_SIGNING_ENDPOINT
    need AUDIVANE_TRUSTED_SIGNING_ACCOUNT
    need AUDIVANE_TRUSTED_SIGNING_PROFILE
    if [ -n "${AUDIVANE_TRUSTED_SIGNING_TOKEN_FILE:-}" ]; then
      token=$(cat -- "$AUDIVANE_TRUSTED_SIGNING_TOKEN_FILE")
    else
      token=$(az account get-access-token --resource https://codesigning.azure.net --query accessToken -o tsv)
    fi
    jsign --storetype TRUSTEDSIGNING --keystore "$AUDIVANE_TRUSTED_SIGNING_ENDPOINT" \
      --storepass "$token" \
      --alias "$AUDIVANE_TRUSTED_SIGNING_ACCOUNT/$AUDIVANE_TRUSTED_SIGNING_PROFILE" \
      --alg SHA-256 --tsmode RFC3161 \
      --tsaurl "${AUDIVANE_SIGN_TIMESTAMP_URL:-http://timestamp.acs.microsoft.com}" \
      --name "Audivane DSP" "$file" >&2
    ;;
  *)
    echo "sign.sh: unknown AUDIVANE_SIGNER '$AUDIVANE_SIGNER' (osslsigncode or trusted-signing)" >&2
    exit 2
    ;;
esac
