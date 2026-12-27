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
- **Aceita legendas** em arquivo, junto com o vídeo ou depois.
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
5. Rode `docker compose up -d` de novo.

O [`.env.example`](.env.example) explica cada opção, inclusive como ligar o Google Drive. Conclua o
assistente antes de abrir o servidor para a internet: até lá, quem chegar primeiro vira administrador.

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
