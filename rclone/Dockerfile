# O rclone oficial com uma correção: quando o Google recusa um pedaço de um envio (429), espera e
# manda aquele pedaço de novo, em vez de recomeçar o arquivo inteiro. Sai daqui quando o oficial fizer isso.
FROM golang:1.26.11 AS build
WORKDIR /src
RUN git clone -q --depth 1 -b v1.75.2 https://github.com/rclone/rclone . \
    && test "$(git rev-parse HEAD)" = be8d6044eacb843b74d335db0c5fbe09222031fe
COPY reenvio.patch /
RUN git apply /reenvio.patch \
    && go test ./backend/drive -run TestUploadRefused \
    && CGO_ENABLED=0 go build -trimpath -ldflags "-s -X github.com/rclone/rclone/fs.Version=v1.75.2-autoflix1" -o /rclone .

FROM rclone/rclone:1.75.2
COPY --from=build /rclone /usr/local/bin/rclone
