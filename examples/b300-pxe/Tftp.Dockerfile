FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends tftpd-hpa \
    && rm -rf /var/lib/apt/lists/*
ENTRYPOINT ["/usr/sbin/in.tftpd"]
