FROM rust:1.85.1-bookworm
RUN apt-get -o Acquire::Retries=0 -o APT::Update::Error-Mode=any update \
 && DEBIAN_FRONTEND=noninteractive apt-get -o Acquire::Retries=0 install -y --no-install-recommends samba socat samba-vfs-modules \
 && rm -rf /var/lib/apt/lists/*
