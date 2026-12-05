#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --locked --release
mkdir -p "$HOME/.local/bin"
install -m 0755 target/release/tctx "$HOME/.local/bin/tctx.next"
mv "$HOME/.local/bin/tctx.next" "$HOME/.local/bin/tctx"
ln -sf "$HOME/.local/bin/tctx" "$HOME/.local/bin/tctx-pytest"
ln -sf "$HOME/.local/bin/tctx" "$HOME/.local/bin/tctx-cargo-test"
ln -sf "$HOME/.local/bin/tctx" "$HOME/.local/bin/tctx-vitest"
ln -sf "$HOME/.local/bin/tctx" "$HOME/.local/bin/tctx-jest"

if [[ "$(uname -s)" == "Darwin" ]]; then
    mkdir -p "$HOME/Library/LaunchAgents"
    plist="$HOME/Library/LaunchAgents/com.dotnetpower.test-context.plist"
    cat >"$plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.dotnetpower.test-context</string>
    <key>ProgramArguments</key>
    <array>
        <string>$HOME/.local/bin/tctx</string>
        <string>daemon</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
</dict>
</plist>
EOF
    launchctl unload "$plist" 2>/dev/null || true
    launchctl load "$plist"
else
    mkdir -p "$HOME/.config/systemd/user/test-context.service.d"
    install -m 0644 deploy/test-context.service "$HOME/.config/systemd/user/test-context.service"
    # Compute host-relative CPU and Memory ceilings (~40% CPU quota, ~15%/22% RAM High/Max)
    # so tctx stays responsive without ever starving primary workloads on any machine size.
    host_cpus="$(nproc 2>/dev/null || echo 4)"
    cpu_quota_cores=$(( (host_cpus * 40 + 50) / 100 ))
    if (( cpu_quota_cores < 2 )); then cpu_quota_cores=2; fi
    if (( cpu_quota_cores > 16 )); then cpu_quota_cores=16; fi
    cpu_quota_pct=$(( cpu_quota_cores * 100 ))

    mem_total_kb="$(awk '/^MemTotal:/ {print $2; exit}' /proc/meminfo 2>/dev/null || echo 8388608)"
    mem_total_mb=$(( mem_total_kb / 1024 ))
    mem_high_mb=$(( (mem_total_mb * 15) / 100 ))
    if (( mem_high_mb < 1024 )); then mem_high_mb=1024; fi
    if (( mem_high_mb > 12288 )); then mem_high_mb=12288; fi
    mem_max_mb=$(( (mem_total_mb * 22) / 100 ))
    if (( mem_max_mb < 2048 )); then mem_max_mb=2048; fi
    if (( mem_max_mb > 16384 )); then mem_max_mb=16384; fi
    if (( mem_max_mb <= mem_high_mb )); then mem_max_mb=$(( mem_high_mb + 1024 )); fi

    cat >"$HOME/.config/systemd/user/test-context.service.d/55-host-relative-budget.conf" <<EOF
[Service]
# Auto-computed by install.sh for this host (${host_cpus} CPUs, ${mem_total_mb} MiB RAM):
# ~40% CPU hard ceiling + low CPUWeight/Nice so primary work always takes precedence.
CPUQuota=${cpu_quota_pct}%
MemoryHigh=${mem_high_mb}M
MemoryMax=${mem_max_mb}M
EOF
    systemctl --user daemon-reload
    systemctl --user enable test-context.service
    systemctl --user restart test-context.service
fi
for attempt in $(seq 1 50); do
    if "$HOME/.local/bin/tctx" ping >/dev/null 2>&1; then
        python3 scripts/configure_subagents.py || true
        exit 0
    fi
    sleep 0.1
done
printf 'test-context daemon did not become ready\n' >&2
exit 1
