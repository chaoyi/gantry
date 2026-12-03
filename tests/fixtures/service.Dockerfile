# Shared image for the fixture services. Each service's build context holds
# only its entrypoint.sh; Compose points every build at this file.
FROM alpine:3.20
RUN apk add --no-cache socat
COPY --chmod=755 entrypoint.sh /entrypoint.sh
ENTRYPOINT ["/entrypoint.sh"]
