# ── build ────────────────────────────────────────────────────────────────────
FROM rust:1.97-bookworm AS build
WORKDIR /app

# Compile the dependencies on their own first: this layer is reused until
# Cargo.toml or Cargo.lock change, so a code-only change rebuilds in seconds.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

# The dashboard under web/ is compiled into the binary, so it is copied too.
COPY src ./src
COPY web ./web
# The placeholder main.rs above was built later than these files were written,
# so cargo would consider the binary up to date without the touch.
RUN touch src/main.rs && cargo build --release --locked

# ── run ──────────────────────────────────────────────────────────────────────
# glibc, libgcc and CA certificates, and nothing else: no shell, no package manager.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /app/target/release/spread-radar /usr/local/bin/spread-radar

# Railway sets PORT itself; this is the default everywhere else.
ENV PORT=8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/spread-radar"]
