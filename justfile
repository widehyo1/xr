set shell := ["bash", "-euo", "pipefail", "-c"]

xr_home := env("XR_HOME", home_directory() / ".xr")
bin_dir := env("CARGO_INSTALL_ROOT", env("CARGO_HOME", home_directory() / ".cargo")) / "bin"

# 인자 없이 실행: 터미널이고 fzf가 있으면 레시피 고르기, 아니면 목록
[private]
default:
    @if [ -t 0 ] && [ -t 1 ] && command -v fzf >/dev/null; then just --justfile '{{justfile()}}' --choose; else just --justfile '{{justfile()}}' --list; fi

# 설치·검사에 필요한 도구 진단. 막히는 항목에는 설치 명령을 보여 준다. 종료 코드 1 = install이 막힘
doctor:
    #!/usr/bin/env bash
    set -uo pipefail
    fail=0
    ok()   { printf '  ok    %s\n' "$1"; }
    warn() { printf '  warn  %s\n        → %s\n' "$1" "$2"; }
    bad()  { printf '  FAIL  %s\n        → %s\n' "$1" "$2"; fail=1; }
    has()  { command -v "$1" >/dev/null 2>&1; }
    if has brew; then pkg='brew install'; elif has apt-get; then pkg='sudo apt-get install -y'; elif has dnf; then pkg='sudo dnf install -y'; elif has pacman; then pkg='sudo pacman -S'; else pkg='<패키지 관리자> install'; fi
    duck='curl https://install.duckdb.org | sh'

    # install에 필요한 것
    if has cargo; then ok "cargo: $(cargo -V 2>/dev/null)"; else bad "cargo가 PATH에 없다" "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"; fi
    if has jq; then ok "jq: $(jq --version 2>/dev/null)"; else bad "jq가 PATH에 없다" "$pkg jq"; fi
    if ! has duckdb; then bad "duckdb가 PATH에 없다" "$duck"
    elif err=$(duckdb -no-agent -init /dev/null :memory: -c 'SELECT 1' 2>&1 >/dev/null); then ok "duckdb: $(duckdb -version 2>/dev/null)"
    else bad "duckdb $(duckdb -version 2>/dev/null | cut -d' ' -f1)이 오래됐다: xj가 쓰는 -no-agent 옵션이 없다 (${err%%$'\n'*})" "$duck   # 그 뒤 $(command -v duckdb) 가 새 버전인지 확인"; fi

    # 없어도 install은 된다
    if has fzf; then ok "fzf (선택)"; else warn "fzf 없음 (선택)" "$pkg fzf"; fi
    # Debian·Ubuntu의 bat 패키지는 실행 파일 이름이 batcat이다
    if has bat; then ok "bat (선택)"; elif has batcat; then ok "bat (선택, batcat)"; else warn "bat 없음 (선택)" "$pkg bat"; fi

    # just check에 필요한 것. clippy는 버전마다 잡는 것이 달라, 오래된 stable에서는 같은 코드가 실패할 수 있다
    if has cargo; then
      if cargo clippy -V >/dev/null 2>&1; then ok "clippy: $(cargo clippy -V 2>/dev/null)"; else warn "clippy 없음: just check가 실패한다" "rustup component add clippy"; fi
      if has rustup; then
        tc=$(rustup show active-toolchain 2>/dev/null | cut -d' ' -f1)
        if has timeout; then line=$(timeout 15 rustup check 2>/dev/null | grep -F "$tc" | head -1); else line=$(rustup check 2>/dev/null | grep -F "$tc" | head -1); fi
        case "$line" in
          *"update available"*) warn "Rust 툴체인이 최신이 아니다(${line#* - }): just check의 clippy가 최신 stable과 다르게 판정할 수 있다" "rustup update stable" ;;
          "") warn "Rust 툴체인이 최신인지 확인하지 못했다(오프라인?)" "rustup check" ;;
          *) ok "Rust 툴체인 최신: $tc" ;;
        esac
      fi
    fi

    echo
    if [ "$fail" -ne 0 ]; then echo "FAIL 항목 때문에 just install이 막힌다. → 의 명령을 실행한 뒤 just doctor를 다시 돌린다."; exit 1; fi
    echo "설치할 수 있다:   just install   (그 뒤 just hooks, xj doctor)"
    echo "코드를 고쳤다면: just check     (clippy + 테스트. warn의 rustup update stable을 먼저 하면 최신 stable 기준으로 본다)"

# 바이너리(xr, xj)를 설치하고 XR_HOME에 justfile·SQL을 배치한다. 먼저 just doctor를 돌려 빠진 도구가 있으면 멈춘다. hook 등록은 별도(just hooks)
install: doctor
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

# clippy + 테스트
check:
    #!/usr/bin/env bash
    set -euo pipefail
    trap 'echo "check 실패. 코드가 그대로인데 실패한다면 도구 버전 차이일 수 있다: just doctor (툴체인이 오래됐으면 rustup update stable)" >&2' ERR
    cargo clippy --release --all-targets -- -D warnings
    cargo test --release
