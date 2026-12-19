# The toolchain that builds ZawSQL for every platform (see publish.sh):
#   Linux and macOS  cargo-zigbuild, with zig as the linker; the base image brings the macOS SDK
#   Windows          cargo-xwin, with clang and lld; it downloads Microsoft's CRT and Windows SDK on first use
#                    (using it means accepting https://go.microsoft.com/fwlink/?LinkId=2086102)
FROM ghcr.io/rust-cross/cargo-zigbuild:latest
RUN apt-get update \
 && apt-get install -y --no-install-recommends clang lld llvm cmake perl make \
 && rm -rf /var/lib/apt/lists/*
RUN rustup toolchain install stable --profile minimal --component clippy,rustfmt \
 && rustup default stable \
 && cargo install --locked cargo-xwin \
 && ln -sf "$(command -v clang)" /usr/local/bin/clang-cl \
 && rustup target add x86_64-pc-windows-msvc x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-apple-darwin aarch64-apple-darwin
