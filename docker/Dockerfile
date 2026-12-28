# Built by the release workflow, which puts the finished programs in amd64/ and arm64/.
FROM scratch
LABEL org.opencontainers.image.source=https://github.com/thenullfault/nullconvert
LABEL org.opencontainers.image.description="Keep playlists in sync between music services"
LABEL org.opencontainers.image.licenses=MIT
ARG TARGETARCH
COPY $TARGETARCH/nullconvert /nullconvert
COPY --chown=65532:65532 data /data
ENV NULLCONVERT_HOME=/data NULLCONVERT_PASTE_LOGIN=1 NULLCONVERT_NO_ANIMATION=1
VOLUME /data
USER 65532:65532
STOPSIGNAL SIGINT
ENTRYPOINT ["/nullconvert"]
CMD ["sync", "watch", "6h"]
