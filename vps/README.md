# Autoflix na VPS

Roda em `/srv/apps/autoflix`, atrás do Caddy que a VPS já tem, com a biblioteca no Google Drive. O GitHub monta as imagens (`.github/workflows/imagens.yml`), e o Projerchestral publica as versões novas.

## O que vai para a pasta

| Arquivo | De onde vem |
|---|---|
| `compose.yaml` | `vps/compose.yaml` |
| `drive.sh` | `drive.sh` |
| `.env` | `vps/.env.example`, preenchido na VPS |
| `drive/config/rclone.conf` | criado com `rclone config`, com acesso só aos arquivos do Autoflix |

Nem o `.env` nem o `rclone.conf` entram no repositório.

## Primeira subida

1. Crie as pastas de dados com o usuário de `PUID` antes de subir. Se o Docker as criar, elas ficam com o root:

   ```bash
   mkdir -p drive/config drive/cache drive/mount jellyfin/config jellyfin/cache api-data/staging && chmod 700 drive/config
   ```

2. Crie `movies` e `series` na pasta do Drive.
3. Suba: `docker compose up -d --wait`.
4. **Antes de ligar o domínio**, conclua o assistente do Jellyfin por um túnel (`ssh -L 8096:127.0.0.1:8096`). Até lá, qualquer um que abrisse o endereço viraria administrador.
5. Cadastre as bibliotecas em `/media/drive/movies` e `/media/drive/series`.
6. Em Rede, ponha o nome do contêiner do Caddy em "Proxies conhecidos". Sem isso, o Jellyfin vê todos os acessos com o mesmo IP.
7. Crie uma chave de API, guarde em `JELLYFIN_API_KEY` no `.env` e rode `docker compose up -d --wait` de novo.
8. Copie `autoflix.caddy` para `/srv/sites`, valide e só então recarregue o Caddy, sem reiniciá-lo. Se a validação falhar, tire o arquivo na hora.

## Bom saber

- O painel troca só as imagens. Mudanças no `compose.yaml` são copiadas à mão.
- Voltar uma versão não desfaz o que mudou nos dados.
- Se o Drive cair durante uma varredura do Jellyfin, nada some, mas o que era novo só aparece na varredura seguinte.
