# d-agent container image. Build:
#   docker build -t d-agent .
# Run the gateway / a channel / a one-shot:
#   docker run --rm -p 8642:8642 -v d-agent-home:/root/.d-agent d-agent gateway --host 0.0.0.0
#   docker run --rm -v d-agent-home:/root/.d-agent -e OPENROUTER_API_KEY d-agent run "hello"
FROM rust:1.85-slim-bookworm AS build
WORKDIR /src
COPY . .
# Low-memory profile: smallest binary, no incremental/debug artifacts.
RUN cargo build --profile lowmem --locked && cp target/lowmem/d-agent /usr/local/bin/d-agent

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git bash && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/d-agent /usr/local/bin/d-agent
VOLUME ["/root/.d-agent"]
EXPOSE 8642
ENTRYPOINT ["d-agent"]
CMD ["--help"]
