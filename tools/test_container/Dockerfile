# What the tests need beside this repository: tools/test_container.py builds and runs it.
FROM rust:1.85.1-bookworm@sha256:e51d0265072d2d9d5d320f6a44dde6b9ef13653b035098febd68cce8fa7c0bc4
RUN apt-get update \
    && apt-get install -y --no-install-recommends fuse3 iptables nftables python3 \
    && rm -rf /var/lib/apt/lists/* \
    && echo user_allow_other >> /etc/fuse.conf \
    && useradd --uid 1000 --user-group --home-dir /work/home --no-create-home tester
ENV CARGO_HOME=/work/cargo CARGO_TARGET_DIR=/work/target HOME=/work/home TMPDIR=/work/tmp \
    LAYERFS_BUILD_COMMIT=1111111111111111111111111111111111111111 LAYERFS_BUILD_DIRTY=false
WORKDIR /work/src
