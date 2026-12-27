# TODO

## 4K/HDR dentro do app no Linux
Adiado em 2026-12-24: sem tela 4K/HDR para testar (a do notebook é 1080p SDR).

- Hoje o player embutido desenha pela CPU e limita a 1080p (`SW_RENDER_MAX` em `desktop/src/backend/inbuilt_player.rs`). Suficiente para a tela atual.
- Caminho preferido: `wl_subsurface` atrás da janela GPUI transparente, com o mpv desenhando pela GPU e os controles do GPUI por cima.
- Validar em protótipo: sincronia ao redimensionar, decodificação na NVIDIA com tela na Intel, picture-in-picture.
- HDR: informar as cores ao compositor (`wp_color_manager_v1`). Precisa de tela compatível.
- X11 continua com o player atual.

## Player
- Evitar recriar a textura de vídeo na GPU a cada quadro.
- Oferecer ao CrustyFin a correção do crash da `libmpv`.

## Importação
- Pedidos: quem não é administrador pede um título, e o administrador aceita.
- Legendas automáticas, pela nossa API e sem o Bazarr (que depende do Sonarr e do Radarr): buscar no OpenSubtitles.com pelo código do arquivo e, sem isso, pelo TMDB com temporada e episódio; guardar pelo mesmo caminho do envio de legendas. Ao importar um arquivo sem português, e com um botão para escolher outra.
- Seed só para sites privados, com meta por site, se um dia forem usados.
- Sonarr e Radarr, só para escolher o que baixar; quem importa continua sendo a nossa API.
- Retomar downloads interrompidos em vez de recomeçar.

## Versões menores (720p e 1080p leve)
Ideias combinadas em 2026-12-24, para depois da primeira versão.

- Importar a versão 720p por outro link, sem converter nada na Oracle.
- Pausar a fila quando alguém assiste ou outro projeto precisa de CPU, ou converter só de madrugada.
- Cópia compatível para originais 720p em HEVC, que nem todo navegador toca.
- Trocar de qualidade sozinho conforme a internet.
- Converter no PC também com AMD, Intel e Apple, e no Windows e no Mac (hoje: NVIDIA no Linux).
- Continuar um envio depois que o servidor reinicia, em vez de recomeçar.
- Cancelar de uma vez as cópias de uma série inteira.

## Servidor (Oracle)
- Limitar as tarefas pesadas do Jellyfin (trickplay, capítulos, varreduras) ou marcar horário.
- Limitar memória e cache de cada contêiner, já que a VPS vai hospedar outros projetos.

## Clientes de celular e navegador
- Estudar reescrever ou adaptar ao estilo Autoflix os clientes Jellyfin mais usados.
- No Jellyfin 12.4, versões de episódio não se agrupam: ficam nas bibliotecas "Séries 720p" e "Séries 1080p leve". O Autoflix já junta tudo num cartão; os outros clientes, não.
