# Packages release binaries. The build context holds linux-amd64/relayorb and linux-arm64/relayorb.
FROM gcr.io/distroless/cc-debian13:nonroot
ARG TARGETARCH
COPY linux-${TARGETARCH}/relayorb /usr/local/bin/relayorb
# A named volume mounted here inherits this ownership.
COPY --chown=65532:65532 data /data
WORKDIR /data
VOLUME /data
ENV RELAYORB_DB=/data/gateway.db RELAYORB_CONFIG=/data/relayorb.json
EXPOSE 8787
ENTRYPOINT ["relayorb"]
CMD ["gateway", "quickstart", "--listen", "0.0.0.0:8787", "--allow-remote"]
