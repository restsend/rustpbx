FROM --platform=$BUILDPLATFORM node:22-bookworm-slim AS console-assets
WORKDIR /build/rustpbx/frontend
COPY frontend/package.json frontend/package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci --ignore-scripts --no-audit --no-fund
COPY frontend/ ./
COPY templates/ /build/rustpbx/templates/
COPY src/addons/ /build/rustpbx/src/addons/
COPY static/ /build/rustpbx/static/
RUN npm run build

FROM debian:trixie-slim

ARG TARGETARCH

LABEL maintainer="shenjindi@miuda.ai"
LABEL org.opencontainers.image.source="https://github.com/restsend/rustpbx"
LABEL org.opencontainers.image.description="A SIP PBX implementation in Rust"

# Set environment variables
ARG DEBIAN_FRONTEND=noninteractive
ENV LANG=C.UTF-8
ENV TZ=UTC

# Install runtime dependencies
RUN --mount=type=cache,target=/var/cache/apt,id=apt-cache-${TARGETARCH},sharing=locked \
    --mount=type=cache,target=/var/lib/apt,id=apt-lib-${TARGETARCH},sharing=locked \
    rm -f /etc/apt/apt.conf.d/docker-clean && \
    apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    tzdata

# Create application directory structure
WORKDIR /app
RUN mkdir -p /app/config /app/sounds /app/templates

# Copy static resources
COPY ./static /app/static
COPY --from=console-assets /build/rustpbx/static/css /app/static/css
COPY --from=console-assets /build/rustpbx/static/vendor /app/static/vendor
COPY ./templates /app/templates
COPY ./locales /app/locales
COPY ./config/sounds /app/config/sounds
RUN ln -s /app/config/sounds /app/sounds

# Copy addon static and templates
COPY ./src/addons/acme/static /app/static/acme
COPY ./src/addons/transcript/static /app/static/transcript
COPY ./src/addons/queue/static /app/static/queue
COPY ./src/addons/acme/templates /app/templates/acme
COPY ./src/addons/archive/templates /app/templates/archive
COPY ./src/addons/queue/templates /app/templates/queue
COPY ./src/addons/transcript/templates /app/templates/transcript

# Copy addon locales
COPY ./src/addons/acme/locales /app/locales/acme
COPY ./src/addons/archive/locales /app/locales/archive
COPY ./src/addons/queue/locales /app/locales/queue
COPY ./src/addons/transcript/locales /app/locales/transcript

# Automatically pick the correct binary based on the architecture being built
# We expect binaries to be placed in bin/amd64/ and bin/arm64/ by the build script
COPY --chmod=0755 bin/${TARGETARCH}/rustpbx /app/rustpbx
COPY --chmod=0755 bin/${TARGETARCH}/sipflow /app/sipflow

ENTRYPOINT ["/app/rustpbx"]
