set shell := ["bash", "-euo", "pipefail", "-c"]

xr_home := env("XR_HOME", home_directory() / ".xr")
bin_dir := env("CARGO_INSTALL_ROOT", env("CARGO_HOME", home_directory() / ".cargo")) / "bin"

stage_dir := justfile_directory() / "target/stage"
# 설치 대상 파일들의 내용 지문. 확인 기록이 지금의 내용에 대한 것인지 가린다
tree_hash := "git ls-files -co --exclude-standard -z src share Cargo.toml Cargo.lock | sort -z | xargs -0 shasum -a 256 | shasum -a 256 | cut -c1-16"

# 설치하지 않고 써 보기: 새 바이너리와 share/의 recipe를 target/stage에 둔다. 실제 세션에서 target/stage/xj 로 실행한다
stage:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --release --locked --quiet
    # recipe는 저장소 것, 자료는 실제 XR_HOME 것을 쓰는 임시 홈(자료 폴더는 심볼릭 링크)
    real="${XR_HOME:-$HOME/.xr}"; home='{{stage_dir}}/home'
    rm -rf "$home" && mkdir -p "$home"
    cp share/justfile share/spool.sql share/views.sql "$home/"
    for d in spool parquet scripts env logs run; do ln -s "$real/$d" "$home/$d"; done
    printf '%s\n' '#!/bin/sh' '# 설치 전 확인용 xj: 새 xr 바이너리와 이 저장소의 recipe를 쓰고, 자료는 실제 XR_HOME을 읽는다' 'export PATH="{{justfile_directory()}}/target/release:$PATH"' 'export XR_HOME="{{stage_dir}}/home"' 'exec "{{justfile_directory()}}/share/xj" "$@"' > '{{stage_dir}}/xj'
    chmod +x '{{stage_dir}}/xj'
    x='{{justfile_directory()}}/target/release/xr hook'
    jq -n --arg x "$x" '{hooks: {PreToolUse: [{matcher: "Bash", hooks: [{type: "command", command: ($x + " pre"), timeout: 5}]}], PostToolUse: [{matcher: "Bash", hooks: [{type: "command", command: ($x + " post"), timeout: 5}]}], PostToolUseFailure: [{matcher: "Bash", hooks: [{type: "command", command: ($x + " post"), timeout: 5}]}]}}' > '{{stage_dir}}/hooks.json'
    echo "recipe 변경: 실제 세션에서 {{stage_dir}}/xj <recipe> 로 실행해 본다"
    echo "hook 변경:   평소 쓰는 권한 모드의 대화형 세션을 claude --settings {{stage_dir}}/hooks.json 으로 열어 Bash를 실행해 본다(헤드리스 -p 는 대화형과 다르게 동작한 적이 있다)"
    echo "확인했으면:  just verified '<무엇을 실행했고 무엇을 봤는지>'"

# 실제 세션에서 확인한 내용을 지금의 소스 지문과 함께 적는다. 이 기록이 있어야 just install이 기존 설치를 덮어쓴다
verified note:
    #!/usr/bin/env bash
    set -euo pipefail
    note='{{note}}'
    [ "${#note}" -ge 20 ] || { echo "무엇을 실행했고 무엇을 봤는지 적는다(20자 이상). just check 통과는 확인이 아니다" >&2; exit 1; }
    just --justfile '{{justfile()}}' check
    mkdir -p '{{stage_dir}}'
    jq -n --arg h "$({{tree_hash}})" --arg n "$note" --arg t "$(date +%FT%T%z)" '{tree: $h, note: $n, at: $t}' > '{{stage_dir}}/verified.json'
    cat '{{stage_dir}}/verified.json'

# 기존 설치를 덮어쓸 때는 지금 내용에 대한 확인 기록(just verified)이 있어야 한다. 첫 설치는 그대로 통과한다
_gate:
    #!/usr/bin/env bash
    set -euo pipefail
    [ -x '{{bin_dir}}/xr' ] || exit 0
    now=$({{tree_hash}}); have=$(jq -r '.tree // ""' '{{stage_dir}}/verified.json' 2>/dev/null || true)
    if [ "$now" != "$have" ]; then
      echo "설치를 막았다: 지금 소스(지문 $now)에 대한 실제 세션 확인 기록이 없다(기록된 지문: ${have:-없음})." >&2
      echo "  1) just stage    — 설치하지 않고 써 볼 준비" >&2
      echo "  2) 실제 세션에서 바뀐 기능을 한 번 실행해 결과를 본다" >&2
      echo "  3) just verified '<무엇을 실행했고 무엇을 봤는지>'" >&2
      echo "  4) just install" >&2
      exit 1
    fi

# 바이너리(xr, xj)를 설치하고 XR_HOME에 justfile·SQL을 배치한다. hook 등록은 별도(just hooks)
install: _gate
    cargo install --path . --locked --quiet
    install -m 755 share/xj '{{bin_dir}}/xj'
    mkdir -p '{{xr_home}}' && chmod 700 '{{xr_home}}'
    install -m 644 share/spool.sql share/views.sql share/justfile '{{xr_home}}/'
    XR_HOME='{{xr_home}}' just --justfile '{{xr_home}}/justfile' init
    @[ ! -f '{{stage_dir}}/verified.json' ] || jq -c '. + {installed_at: (now | todate)}' '{{stage_dir}}/verified.json' >> '{{xr_home}}/install.log'

# Claude Code ~/.claude/settings.json에 xr hook 등록 (백업을 남긴다)
hooks:
    '{{bin_dir}}/xr' hooks install --bin '{{bin_dir}}/xr'

# hook 해제
unhooks:
    '{{bin_dir}}/xr' hooks uninstall

watch_label := "io.xr.watch"
watch_plist := home_directory() / "Library/LaunchAgents" / watch_label + ".plist"

# 주기 검사기(xr watch --once)를 launchd에 1분 간격으로 등록한다(macOS). 다시 부르면 내용을 갱신한다
watch-install threshold="600":
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p "$(dirname '{{watch_plist}}')" '{{xr_home}}'
    sed -e 's|@XR@|{{bin_dir}}/xr|g' -e 's|@THRESHOLD@|{{threshold}}|g' -e 's|@XR_HOME@|{{xr_home}}|g' share/io.xr.watch.plist > '{{watch_plist}}'
    plutil -lint '{{watch_plist}}'
    launchctl bootout "gui/$(id -u)/{{watch_label}}" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" '{{watch_plist}}'
    launchctl print "gui/$(id -u)/{{watch_label}}" | grep -E 'state|run interval|last exit' || true

# 주기 검사기 등록 해제
watch-uninstall:
    launchctl bootout "gui/$(id -u)/{{watch_label}}" 2>/dev/null || true
    rm -f '{{watch_plist}}'

check:
    cargo clippy --release --all-targets -- -D warnings
    cargo test --release
