#!/bin/sh
# Entrega ao qBittorrent a chave com que a autoflix-api fala com ele. Sem isto, ele inventaria uma
# senha a cada início. O resto das opções quem define é a api.
file=/config/qBittorrent/config/qBittorrent.conf
if ! echo "$QBITTORRENT_KEY" | grep -qE '^qbt_[A-Za-z0-9]{28}$'; then
    echo "QBITTORRENT_KEY precisa ser qbt_ e mais 28 letras ou números" >&2
    exit 1
fi
umask 077
mkdir -p "${file%/*}"
if grep -q '^APIKey=' "$file" 2>/dev/null; then
    sed -i "s/^APIKey=.*/APIKey=$QBITTORRENT_KEY/" "$file"
else
    cat > "$file" <<EOF
[BitTorrent]
Session\DefaultSavePath=/downloads

[Meta]
MigrationVersion=9999

[WebUI]
Port=8080
APIKey=$QBITTORRENT_KEY
EOF
fi
umask 022
exec qbittorrent-nox --confirm-legal-notice --profile=/config
