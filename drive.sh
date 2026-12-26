#!/bin/sh
# Monta a biblioteca do Google Drive em /drive/rw/drive e a repete, só para leitura, em
# /drive/ro/drive. Os outros contêineres recebem a pasta de cima: assim uma montagem nova,
# depois de uma queda, aparece para eles sem precisar reiniciá-los.
rw=/drive/rw/drive
ro=/drive/ro/drive
inner=/mnt
# O que falta chegar ao Drive, ao lado da montagem, para a API contar ao app.
report=/drive/rw/enviando.json
socket=/tmp/rclone.sock

unmount() { while umount -l "$1" 2>/dev/null; do :; done; }

# O que sobrou de uma queda impede montar de novo.
unmount $ro
unmount $rw
mkdir -p $rw $ro
# Sem a montagem, ninguém escreve aqui por engano.
chmod 555 $rw $ro

ask() { rclone rc --unix-socket $socket "$1" 2>/dev/null; }

report() {
	queue=$(ask vfs/queue) && stats=$(ask core/stats) || return
	printf '{"queue":%s,"stats":%s}' "$queue" "$stats" >$report.tmp && mv $report.tmp $report
}

rm -f $socket $report
# O controle só atende dentro deste contêiner.
rclone "$@" --rc --rc-addr unix://$socket $rw &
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

while kill -0 $pid 2>/dev/null; do
	report
	# Em segundo plano, para um sinal ser atendido na hora.
	sleep 5 &
	wait $!
done

wait $pid
code=$?
rm -f $report
unmount $ro
unmount $rw
exit $code
