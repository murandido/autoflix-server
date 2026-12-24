#!/bin/sh
# Monta a biblioteca do Google Drive em /drive/rw/drive e a repete, só para leitura, em
# /drive/ro/drive. Os outros contêineres recebem a pasta de cima: assim uma montagem nova,
# depois de uma queda, aparece para eles sem precisar reiniciá-los.
rw=/drive/rw/drive
ro=/drive/ro/drive
inner=/mnt

unmount() { while umount -l "$1" 2>/dev/null; do :; done; }

# O que sobrou de uma queda impede montar de novo.
unmount $ro
unmount $rw
mkdir -p $rw $ro
# Sem a montagem, ninguém escreve aqui por engano.
chmod 555 $rw $ro

rclone "$@" $rw &
pid=$!
trap 'unmount $ro; kill -TERM $pid' TERM INT

while kill -0 $pid 2>/dev/null; do
	if mountpoint -q $rw; then
		# Marca como só leitura num lugar interno e publica depois: a marca só chega aos
		# outros contêineres se já estiver lá quando a montagem aparece.
		mount --bind $rw $inner && mount -o remount,bind,ro,nosuid,nodev $inner &&
			mount --bind $inner $ro && umount $inner || kill -TERM $pid
		break
	fi
	sleep 1
done

# O sinal interrompe o primeiro "wait"; o segundo espera o rclone sair de fato.
wait $pid
wait $pid
code=$?
unmount $ro
unmount $rw
exit $code
