FROM ubuntu:24.04@sha256:541f4bc68ba6724c7bbf055e3f8e9fd1be134f690a5521a22e7904249ed82f09
RUN apt-get update && apt-get install -y --no-install-recommends ffmpeg iproute2 && rm -rf /var/lib/apt/lists/*
COPY bench.tar /bench.tar
COPY <<'SH' /bench.sh
set -eu
# Bencher starts the VM with loopback down. The client and Jelly share this VM.
if [ "$(cat /sys/class/net/lo/operstate)" = down ]; then
    ip link set dev lo up
fi
tar -C / -xf /bench.tar
/requests --bench --color never --sample-count 20 --sample-size 1 > /tmp/divan
# Jelly prints its listening address while Divan is printing the first row.
sed -E '/127\.0\.0\.1:[0-9]+$/ {N;s/127\.0\.0\.1:[0-9]+\n//;}' /tmp/divan
SH
ENTRYPOINT ["sh", "/bench.sh"]
