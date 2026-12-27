# Autoflix na VPS

Roda em `/srv/apps/autoflix`, atrás do Caddy que a VPS já tem, com a biblioteca no Google Drive. O GitHub monta as imagens (`.github/workflows/imagens.yml`), e o Projerchestral publica as versões novas.

## O que vai para a pasta

| Arquivo | De onde vem |
|---|---|
| `compose.yaml` | `vps/compose.yaml` |
| `drive.sh`, `qbittorrent.sh` | a raiz do repositório |
| `dfindexer.yml` | `vps/dfindexer.yml` |
| `vpn.env` | os dados da VPN, como em [Torrents](../README.md#torrents) |
| `.env` | `vps/.env.example`, preenchido na VPS |
| `drive/config/rclone.conf` | criado com `rclone config`, com acesso só aos arquivos do Autoflix |

Nem o `.env`, nem o `vpn.env`, nem o `rclone.conf` entram no repositório.

## Primeira subida

1. Crie as pastas de dados com o usuário de `PUID` antes de subir. Se o Docker as criar, elas ficam com o root:

   ```bash
   mkdir -p drive/config drive/cache drive/mount jellyfin/config jellyfin/cache api-data/staging/torrents torrent/gluetun torrent/qbittorrent torrent/prowlarr && chmod 700 drive/config
   ```

2. Deixe o painel ler a configuração e trocar as imagens. Sem isso, a publicação para com "defina PGID no .env":

   ```bash
   sudo chgrp projerchestral . compose.yaml .env vpn.env && sudo chmod 2770 . && sudo chmod 660 compose.yaml && sudo chmod 640 .env vpn.env
   ```

   Não use `-R`: as pastas de dados continuam só do usuário de `PUID`.
3. Crie `movies` e `series` na pasta do Drive.
4. Suba: `docker compose up -d --wait`.
5. **Antes de ligar o domínio**, conclua o assistente do Jellyfin por um túnel (`ssh -L 8096:127.0.0.1:8096`). Até lá, qualquer um que abrisse o endereço viraria administrador.
6. Cadastre as bibliotecas em `/media/drive/movies` e `/media/drive/series`.
7. Em Rede, ponha o nome do contêiner do Caddy em "Proxies conhecidos". Sem isso, o Jellyfin vê todos os acessos com o mesmo IP.
8. Crie uma chave de API, guarde em `JELLYFIN_API_KEY` no `.env` e rode `docker compose up -d --wait` de novo. Para a busca de títulos, faça o mesmo com `TMDB_TOKEN`; para as legendas automáticas, com `OPENSUBTITLES_KEY` e `SUBDL_KEY`. Os animes não pedem chave: usam o AniList e a lista [Fribb/anime-lists](https://github.com/Fribb/anime-lists), que a API baixa uma vez por semana.
9. Copie `autoflix.caddy` para `/srv/sites`, valide e só então recarregue o Caddy, sem reiniciá-lo. Se a validação falhar, tire o arquivo na hora.

## Backup

Todo dia, às 4h30, `backup.py` guarda usuários, progresso, favoritos, bibliotecas, capas, a lista de importações, o `compose.yaml` e o `.env` na pasta `Autoflix-backup` do Drive, sem parar o Jellyfin. Ficam 7 diários, 4 semanais e 6 mensais. O app avisa os administradores se o último passar de 3 dias.

Os vídeos já estão no Drive e não entram. A autorização do Drive também não, para não ficar guardada em mais um lugar.

### Instalar

1. **No seu PC**, crie as duas chaves. A pública tranca os backups, e só a privada os abre:

   ```bash
   export GNUPGHOME=$(mktemp -d)
   gpg --batch --passphrase '' --quick-gen-key "Autoflix backup" default default never
   gpg --armor --export > chave.asc
   (umask 077; gpg --armor --export-secret-keys > autoflix-backup-privada.asc)
   gpgconf --kill all; rm -r "$GNUPGHOME"; unset GNUPGHOME
   ```

2. Guarde o conteúdo de `autoflix-backup-privada.asc` no gerenciador de senhas. **Sem ela, ninguém abre os backups**, e ela nunca vai para a VPS.
3. Na VPS, crie `/srv/apps/autoflix/backup` com modo 700 e ponha ali `chave.asc` e `vps/backup.py`.
4. Copie `autoflix-backup.service` e `autoflix-backup.timer` para `/etc/systemd/system` e faça o primeiro na hora:

   ```bash
   sudo systemctl daemon-reload
   sudo systemctl start autoflix-backup.service && sudo systemctl enable --now autoflix-backup.timer
   journalctl -u autoflix-backup -n 20
   ```

### Restaurar

1. Baixe o backup de `Autoflix-backup` pelo site do Drive e abra-o no PC, numa pasta nova. O que sai dali não está trancado: tem o `.env` e os usuários.

   ```bash
   python3 vps/backup.py abrir autoflix-AAAA-MM-DDT043000.tar.zst.gpg autoflix-backup-privada.asc volta
   ```

2. Na VPS, com os contêineres parados (`docker compose down`), tire do lugar `jellyfin/config` e `api-data`, sem apagar, e ponha os de `volta`. Numa máquina nova, siga a primeira subida com os arquivos de `volta` e pule o assistente, as bibliotecas e a chave de API, que já vêm prontos.
3. Tudo dentro de `jellyfin/config` e `api-data` precisa ser do usuário de `PUID`. Recrie `api-data/staging`.
4. Se a autorização do Drive se perdeu, refaça com `rclone config` e **com o mesmo cliente do Google Cloud**: o acesso só alcança os arquivos que esse cliente criou. Com outro, a biblioteca aparece vazia.
5. Suba com `docker compose up -d --wait` e instale o backup de novo.

## Bom saber

- Os sites do Prowlarr são cadastrados por um túnel (`ssh -L 9696:127.0.0.1:9696`), em `http://localhost:9696`. Eles e o `vpn.env` não entram no backup.
- Os sites brasileiros vêm do "DF Indexer", que o Prowlarr já lista. Cadastre-o uma vez para cada site (Starck, Rede e Tfilme) no campo Scraper. O Comando recusa o endereço da VPS.
- O app do navegador é outro projeto, com repositório e pasta próprios (`autoflix-web`). Daqui, ele só usa o domínio: as rotas dele ficam em `/srv/sites/autoflix.d`, que o `autoflix.caddy` inclui.
- Um filme importado toca na hora, mas ainda leva alguns minutos para chegar ao Drive. O app mostra o andamento e avisa se passar de 2 horas. Até lá, a única cópia está em `drive/cache`: não apague essa pasta.
- Mudar o `drive.sh` pede recriar o contêiner do rclone, e a biblioteca some por alguns segundos.
- Os backups ficam na mesma conta do Google que os vídeos. Perder a conta é perder os dois.
- O painel troca só as imagens. Mudanças no `compose.yaml` são copiadas à mão.
- Voltar uma versão não desfaz o que mudou nos dados.
- Se o Drive cair durante uma varredura do Jellyfin, nada some, mas o que era novo só aparece na varredura seguinte.
