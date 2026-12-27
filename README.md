# Autoflix: servidor

O lado do servidor de uma locadora particular: Jellyfin, importação de filmes e séries por link ou direto
do computador, cópias menores para internet lenta e, se quiser, a biblioteca inteira no Google Drive.

O aplicativo de desktop fica em [autoflix-desktop](https://github.com/murandido/autoflix-desktop). Os outros
clientes do Jellyfin também funcionam, sem a parte de importação.

## O que ele faz

- **Importa** por link HTTP ou recebe arquivos do computador, um por vez, sem encher o disco.
- **Encontra o título** no TMDB e diz o que já está na biblioteca. Animes são achados também pelo AniList, e
  cada arquivo vai para a temporada e o episódio certos.
- **Guarda versões**: dublado, legendado e dual áudio, e cópias em 720p ou 1080p leve. A conversão roda no
  servidor com teto de processador e memória, ou emprestada a um PC com o aplicativo aberto.
- **Procura e baixa torrents**, se você ligar, sempre por dentro de uma VPN e sem semear depois.
- **Acompanha séries**: procura cada episódio novo e o põe na biblioteca sozinho, dublado ou legendado.
- **Aceita legendas** em arquivo, junto com o vídeo ou depois, e procura em português no OpenSubtitles.com e
  no SubDL as que faltarem.
- **Usa o Google Drive** como biblioteca, com cache local e aviso do que ainda não terminou de subir.
- **Faz backup** diário e trancado do que não são vídeos (só na VPS).

## Como se encaixa

```
aplicativo ──> Caddy ──┬── /autoflix/* ──> api ──> converter
                       └── o resto ──────> jellyfin
                                             │
                          biblioteca: disco local ou rclone (Google Drive)
```

| Pasta | O que tem |
| :--- | :--- |
| `api/` | A `autoflix-api` e o conversor, em Rust (axum) |
| `rclone/` | O rclone com uma correção no reenvio de pedaços ao Drive |
| `vps/` | Compose, Caddy e backup da produção, com o [passo a passo](vps/README.md) |
| `compose.yaml` | Tudo junto em uma máquina só |
| `compose.drive.yaml`, `drive.sh` | A biblioteca no Google Drive, por cima do anterior |
| `compose.torrent.yaml`, `qbittorrent.sh` | Torrents por dentro de uma VPN, também por cima |

## Rodar na sua máquina

É preciso ter o Docker com o Compose.

```bash
cp .env.example .env
mkdir -p jellyfin/config jellyfin/cache api-data/staging media-teste/movies media-teste/series
docker compose up -d --build
```

1. Abra `http://127.0.0.1:8080` e conclua o assistente do Jellyfin.
2. Cadastre as bibliotecas `/media/movies` (filmes) e `/media/series` (séries).
3. No painel do Jellyfin, crie uma chave de API e guarde em `JELLYFIN_API_KEY` no `.env`.
4. Para a busca de títulos, guarde em `TMDB_TOKEN` o "Token de leitura da API", gratuito, do
   [TMDB](https://www.themoviedb.org/settings/api).
5. Para as legendas automáticas, guarde em `OPENSUBTITLES_KEY` uma chave gratuita do
   [OpenSubtitles.com](https://www.opensubtitles.com/consumers) e em `SUBDL_KEY` a do
   [SubDL](https://subdl.com/panel/api). Uma das duas basta.
6. Rode `docker compose up -d` de novo.

O [`.env.example`](.env.example) explica cada opção, inclusive como ligar o Google Drive. Conclua o
assistente antes de abrir o servidor para a internet: até lá, quem chegar primeiro vira administrador.

## Torrents

Opcional e desligado por padrão. O [Prowlarr](https://prowlarr.com) procura nos sites que você cadastrar, e o qBittorrent baixa sempre por dentro de uma VPN ([Gluetun](https://github.com/qdm12/gluetun)): se ela cair, o download para, e nada sai pelo endereço do servidor. Ao terminar, o torrent é apagado, sem ficar semeando.

É preciso um serviço de VPN que permita P2P.

1. Crie o `vpn.env` com os dados do seu serviço, conforme a [página dele no Gluetun](https://github.com/qdm12/gluetun-wiki/tree/main/setup/providers), e proteja-o com `chmod 600 vpn.env`. Por exemplo:

   ```sh
   VPN_SERVICE_PROVIDER=protonvpn
   VPN_TYPE=wireguard
   WIREGUARD_PRIVATE_KEY=...
   SERVER_COUNTRIES=Brazil
   # Se o serviço redireciona portas, acha mais fontes. Se não, tire as duas linhas.
   VPN_PORT_FORWARDING=on
   PORT_FORWARD_ONLY=on
   ```

2. No `.env`, preencha `QBITTORRENT_KEY` e `PROWLARR_KEY` e acrescente `compose.torrent.yaml` ao `COMPOSE_FILE`.
3. Crie as pastas com o seu usuário e suba tudo:

   ```sh
   mkdir -p api-data/staging/torrents torrent/gluetun torrent/qbittorrent torrent/prowlarr
   docker compose up -d
   ```

4. Abra `http://localhost:9696` e cadastre os sites no Prowlarr. O painel só abre na própria máquina; de outra, use `ssh -L 9696:127.0.0.1:9696 servidor`.

Com a busca ligada, "Acompanhar série" também aparece no app. O servidor confere no TMDB o que já foi ao ar, procura o que falta com o áudio e a qualidade pedidos e importa. O que ainda não saiu, ou só saiu com o outro áudio, ele procura de novo mais tarde; um download parado dá lugar a outra opção. Um episódio que você cancelar ou apagar da biblioteca não volta sozinho.

O botão "Buscar opções de download" aparece na tela Importar do app, que também aceita links magnet e arquivos `.torrent`. Baixe apenas o que você tem direito de baixar.

## Desenvolver

```bash
cd api && cargo test
```

Cada envio à `main` que mexe em `api/` roda os testes e publica as imagens ARM da VPS no GitHub Container
Registry. As rotas da API ficam em `/autoflix` e usam o login do Jellyfin; importar é só para administradores.

O que falta está em [`TODO.md`](TODO.md).

## Licença

[MIT](LICENSE). O Autoflix não tem ligação com o projeto Jellyfin.

Este produto usa a API do TMDB, mas não é endossado nem certificado pelo TMDB. Os animes usam o
[AniList](https://anilist.co) e a lista [Fribb/anime-lists](https://github.com/Fribb/anime-lists).
