# OpenAgentHarness in a container.
#
#   docker build -t oah .
#   docker run --rm -it oah --help
#   docker run --rm -it -v "$PWD:/work" -w /work \
#     -e ANTHROPIC_API_KEY oah run "fix the failing test"
#
# Multi-stage: the build stage carries the Rust toolchain; the
# runtime stage is a slim Debian with just the binary, CA
# certificates (provider HTTPS), and git (the harness shells
# out to git for repo work: diffs, the surgical scope check,
# worktrees). State (sessions, traces, artifacts, the Agent
# Graph) lives under the oah user's data dir — mount a volume
# at /home/oah/.local/share/oah to keep it across runs.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked --bin oah

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 1000 oah
COPY --from=build /src/target/release/oah /usr/local/bin/oah
USER oah
WORKDIR /home/oah
ENTRYPOINT ["oah"]
CMD ["--help"]
