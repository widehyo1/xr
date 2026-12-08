set shell := ["bash", "-euo", "pipefail", "-c"]

# 바이너리를 설치하고 ~/.xr에 justfile·SQL을 배치한다
install:
    cargo install --path . --locked --quiet
    mkdir -p ~/.xr && chmod 700 ~/.xr
    install -m 644 share/spool.sql share/views.sql share/justfile ~/.xr/
    install -m 755 share/xj ~/.cargo/bin/xj
    just --justfile ~/.xr/justfile init

check:
    cargo clippy --release -- -D warnings
    cargo test --release
