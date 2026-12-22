FROM ubuntu:24.04

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates iproute2 libcephfs2 librados2 librbd1 libseccomp2 libcap-ng0 \
    && rm -rf /var/lib/apt/lists/*

COPY remud SHA256SUMS /tmp/remu/
RUN cd /tmp/remu \
    && grep '  remud$' SHA256SUMS | sha256sum -c - \
    && install -m 0755 remud /usr/local/bin/remud \
    && rm -rf /tmp/remu \
    && remud --version

VOLUME ["/var/lib/remu"]
ENTRYPOINT ["/usr/local/bin/remud"]
CMD ["--role", "networkonly", "--listen", "127.0.0.1:8080", "--snapshots", "/var/lib/remu"]
