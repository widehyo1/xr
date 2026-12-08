set shell := ["bash", "-euo", "pipefail", "-c"]

xr_home := env("XR_HOME", home_directory() / ".xr")
bin_dir := env("CARGO_INSTALL_ROOT", env("CARGO_HOME", home_directory() / ".cargo")) / "bin"

# 바이너리(xr, xj)를 설치하고 XR_HOME에 justfile·SQL을 배치한다. hook 등록은 별도(just hooks)
install:
    cargo install --path . --locked --quiet
    install -m 755 share/xj '{{bin_dir}}/xj'
    mkdir -p '{{xr_home}}' && chmod 700 '{{xr_home}}'
    install -m 644 share/spool.sql share/views.sql share/justfile '{{xr_home}}/'
    XR_HOME='{{xr_home}}' just --justfile '{{xr_home}}/justfile' init

# Claude Code ~/.claude/settings.json에 xr hook 등록 (백업을 남긴다)
hooks:
    '{{bin_dir}}/xr' hooks install --bin '{{bin_dir}}/xr'

# hook 해제
unhooks:
    '{{bin_dir}}/xr' hooks uninstall

check:
    cargo clippy --release --all-targets -- -D warnings
    cargo test --release
