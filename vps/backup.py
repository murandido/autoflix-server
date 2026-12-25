#!/usr/bin/env python3
"""Backup do Autoflix: uma cópia trancada, por dia, numa pasta do Google Drive fora da biblioteca.

  backup.py fazer                        copia, envia, confere e apaga as antigas
  backup.py abrir ARQUIVO CHAVE PASTA    abre um backup numa pasta vazia, com a chave guardada fora daqui

A VPS só tem a chave pública (backup/chave.asc), que tranca e não abre.
"""
import datetime as dt
import fcntl
import io
import os
import pathlib
import re
import shutil
import sqlite3
import subprocess
import sys
import tarfile
import tempfile

RAIZ = pathlib.Path(os.environ.get("AUTOFLIX_DIR", "/srv/apps/autoflix"))
DESTINO = os.environ.get("BACKUP_REMOTE", "gdrive:Autoflix-backup")
RCLONE = "rclone/rclone:1.75.2"
DIAS, SEMANAS, MESES = 7, 4, 6
NOME = re.compile(r"autoflix-(\d{4}-\d\d-\d\d)T\d{6}\.tar\.zst\.gpg")
# Só o que não dá para refazer. A autorização do Drive fica de fora de propósito.
ENTRA = ["compose.yaml", "drive.sh", ".env", "jellyfin/config", "api-data"]
FORA = {"jellyfin/config/log", "jellyfin/config/data/SQLiteBackups", "api-data/staging", "api-data/last-backup"}


def arquivos():
    """Cada caminho que entra, a partir da raiz. Os bancos vão à parte."""
    for nome in ENTRA:
        topo = RAIZ / nome
        if not topo.exists():
            raise SystemExit(f"não achei {topo}")
        yield nome
        if topo.is_file():
            continue
        for pasta, pastas, soltos in os.walk(topo, onerror=falhou):
            rel = pathlib.Path(pasta).relative_to(RAIZ)
            pastas[:] = sorted(p for p in pastas if str(rel / p) not in FORA)
            for n in [*pastas, *sorted(soltos)]:
                if str(rel / n) not in FORA and not re.search(r"\.db(-wal|-shm|-journal)?$", n):
                    yield str(rel / n)


def falhou(erro):
    raise erro


def copia_banco(origem, copia):
    """O recurso do próprio SQLite: uma foto inteira, com o Jellyfin ligado e gravando."""
    de = sqlite3.connect(f"{origem.resolve().as_uri()}?mode=ro", uri=True, timeout=60)
    para = sqlite3.connect(copia)
    try:
        de.backup(para)
        para.execute("PRAGMA journal_mode=DELETE")
        estado = para.execute("PRAGMA integrity_check").fetchone()[0]
    finally:
        para.close()
        de.close()
    if estado != "ok":
        raise SystemExit(f"a cópia de {origem.name} saiu com defeito: {estado}")


def junta(tar, tmp):
    for rel in arquivos():
        origem = RAIZ / rel
        try:
            info = tar.gettarinfo(origem, rel)
            # Lido inteiro antes de gravar: o arquivo pode mudar de tamanho no meio.
            dados = origem.read_bytes() if info and info.isfile() else None
        except FileNotFoundError:
            continue  # Apagado depois de listado.
        if info is None:
            continue
        if dados is not None:
            # Dois nomes do mesmo arquivo entram como dois arquivos.
            info.type, info.linkname, info.size = tarfile.REGTYPE, "", len(dados)
        tar.addfile(info, None if dados is None else io.BytesIO(dados))
    bancos = sorted((RAIZ / "jellyfin/config").rglob("*.db"))
    bancos = [b for b in bancos if not any(str(b.relative_to(RAIZ)).startswith(f + "/") for f in FORA)]
    if RAIZ / "jellyfin/config/data/jellyfin.db" not in bancos:
        raise SystemExit("não achei o banco do Jellyfin")
    for banco in bancos:
        copia = tmp / "banco"
        copia_banco(banco, copia)
        info = tar.gettarinfo(copia, str(banco.relative_to(RAIZ)))
        with copia.open("rb") as f:
            tar.addfile(info, f)
        copia.unlink()


def tranca(destino, tmp):
    """tar | zstd | gpg: nada fica escrito aberto, além da cópia passageira do banco."""
    casa = tmp / "gpg"
    casa.mkdir(mode=0o700)
    zstd = subprocess.Popen(["zstd", "-q", "-6"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    gpg = subprocess.Popen(
        ["gpg", "--homedir", casa, "--batch", "--quiet", "--no-options", "--trust-model", "always",
         "--compress-algo", "none", "--recipient-file", RAIZ / "backup/chave.asc", "--output", destino, "--encrypt"],
        stdin=zstd.stdout)
    zstd.stdout.close()
    try:
        with tarfile.open(fileobj=zstd.stdin, mode="w|") as tar:
            junta(tar, tmp)
    except BrokenPipeError:
        pass  # Quem fechou o cano diz por quê, logo abaixo.
    finally:
        try:
            zstd.stdin.close()
        except BrokenPipeError:
            pass
        fim = zstd.wait(), gpg.wait()
    if any(fim):
        raise SystemExit(f"não consegui trancar o backup (zstd {fim[0]}, gpg {fim[1]})")


def rclone(*args, pasta):
    """No contêiner, com uma cópia da configuração: a do Autoflix em uso não é tocada."""
    montar = ["-v", f"{RAIZ}/drive/config:/config:ro", "-v", f"{pasta}:/saida:ro"]
    if local := os.environ.get("BACKUP_LOCAL"):  # Só nos testes, no lugar do Drive.
        montar += ["-v", f"{local}:/local"]
    r = subprocess.run(
        ["docker", "run", "--rm", "--cap-drop=ALL", "--cap-add=DAC_OVERRIDE", "--security-opt=no-new-privileges",
         "--security-opt=label=disable", "--memory=512m", "--tmpfs=/tmp:mode=700", *montar, "--entrypoint=/bin/sh", RCLONE,
         "-c", 'cp /config/rclone.conf /tmp/r.conf && exec rclone --config /tmp/r.conf "$@"', "rclone", *args],
        stdout=subprocess.PIPE, text=True, timeout=3600)
    if r.returncode:
        raise SystemExit(f"o rclone falhou em {args[0]} ({r.returncode})")
    return r.stdout


def ficam(nomes):
    """O mais novo de cada um dos últimos 7 dias, 4 semanas e 6 meses com backup."""
    novos = sorted((n for n in nomes if NOME.fullmatch(n)), reverse=True)
    fica = set()
    for quantos, formato in (DIAS, "%Y-%m-%d"), (SEMANAS, "%G-%V"), (MESES, "%Y-%m"):
        vistos = {}
        for n in novos:
            vistos.setdefault(dt.date.fromisoformat(NOME.fullmatch(n)[1]).strftime(formato), n)
        fica.update(list(vistos.values())[:quantos])
    return fica


def fazer():
    os.umask(0o077)
    base = RAIZ / "backup"
    if not (base / "chave.asc").is_file():
        raise SystemExit(f"falta a chave pública em {base}/chave.asc")
    trava = open(base / "trava", "w")
    try:
        fcntl.flock(trava, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        raise SystemExit("já há um backup em andamento")
    tmp = base / "tmp"
    shutil.rmtree(tmp, ignore_errors=True)  # De uma queda no meio.
    saida = tmp / "saida"
    saida.mkdir(parents=True)
    try:
        nome = f"autoflix-{dt.datetime.now():%Y-%m-%dT%H%M%S}.tar.zst.gpg"
        tranca(saida / nome, tmp)
        rclone("copy", "--immutable", "/saida", DESTINO, pasta=saida)
        # Compara tamanho e hash do que chegou.
        rclone("check", "--one-way", "/saida", DESTINO, pasta=saida)
        (RAIZ / "api-data/last-backup").touch()  # A data deste arquivo é o que a API informa.
        print(f"enviado e conferido: {nome}, {(saida / nome).stat().st_size / 1e6:.1f} MB")

        la = [n for n in rclone("lsf", "--files-only", DESTINO, pasta=saida).splitlines() if NOME.fullmatch(n)]
        fica = ficam(la) | {nome}
        for velho in sorted(set(la) - fica):
            rclone("deletefile", f"{DESTINO}/{velho}", pasta=saida)
            print("apagado:", velho)
        print("guardados:", len(fica))
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def abrir(arquivo, chave, pasta):
    os.umask(0o077)
    pasta = pathlib.Path(pasta)
    pasta.mkdir(parents=True, exist_ok=True)
    if any(pasta.iterdir()):
        raise SystemExit(f"{pasta} não está vazia")
    # Num chaveiro passageiro, para a chave não ficar no de quem roda.
    with tempfile.TemporaryDirectory() as casa:
        gpg = ["gpg", "--homedir", casa, "--batch", "--quiet", "--no-options"]
        try:
            subprocess.run([*gpg, "--import", chave], check=True)
            # Aberto por inteiro antes de extrair: o gpg só acusa um arquivo adulterado no fim.
            claro = pathlib.Path(casa) / "claro"
            subprocess.run([*gpg, "--output", claro, "--decrypt", arquivo], check=True)
            subprocess.run(["tar", "--zstd", "-xpf", claro, "-C", pasta], check=True)
        except subprocess.CalledProcessError as e:
            raise SystemExit(f"não consegui abrir o backup ({e.cmd[0]} {e.returncode})")
        finally:
            subprocess.run(["gpgconf", "--homedir", casa, "--kill", "all"], check=False)
    print("aberto em", pasta)


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["fazer"]:
            fazer()
        case ["abrir", arquivo, chave, pasta]:
            abrir(arquivo, chave, pasta)
        case _:
            raise SystemExit(__doc__)
