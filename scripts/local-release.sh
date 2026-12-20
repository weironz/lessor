#!/usr/bin/env bash
# lessor 本地发版脚本（供 justfile 调用，不依赖 GitHub Actions 额度）。
#
# 子命令：
#   check                   校验四处版本号、公钥、前端构建与全量 fmt/clippy/test
#   windows [auto|require|off]  构建 Windows CLI 压缩包与 NSIS 安装程序（可选自动更新签名）
#   linux                   通过 Docker 构建 Linux x86_64 二进制与命令行压缩包
#   sbom                    生成 SPDX SBOM（优先用本机 syft，否则用 anchore/syft 容器）
#   docker [hub] [acr_reg] [acr_ns]  构建并推送 Docker Hub 与阿里云 ACR 镜像
#   publish                 校验产物、打 tag、推送到远端并发布 GitHub Release
#   all [auto|require|off]  清空 release-dist/ 后串行执行完整发布链路

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}"

DIST_DIR="${ROOT}/release-dist"

read_version() {
    sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n1
}

repo_slug() {
    gh repo view --json nameWithOwner -q .nameWithOwner 2>/dev/null || echo "weironz/lessor"
}

cmd_check() {
    local cargo_ver tauri_cargo_ver pkg_ver tauri_ver
    cargo_ver="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n1)"
    tauri_cargo_ver="$(sed -n 's/^version = "\([^"]*\)"/\1/p' ui/src-tauri/Cargo.toml | head -n1)"
    pkg_ver="$(sed -n 's/.*"version": "\([^"]*\)".*/\1/p' ui/package.json | head -n1)"
    tauri_ver="$(sed -n 's/.*"version": "\([^"]*\)".*/\1/p' ui/src-tauri/tauri.conf.json | head -n1)"

    echo "==> 版本校验: cargo=${cargo_ver} tauri_cargo=${tauri_cargo_ver} pkg=${pkg_ver} tauri=${tauri_ver}"
    if [ -z "${cargo_ver}" ] || [ "${cargo_ver}" != "${tauri_cargo_ver}" ] || [ "${cargo_ver}" != "${pkg_ver}" ] || [ "${cargo_ver}" != "${tauri_ver}" ]; then
        echo "错误：四处版本号不一致，请先执行 just version <版本号>" >&2
        exit 1
    fi

    if grep -q 'PUBKEY_PLACEHOLDER' ui/src-tauri/tauri.conf.json; then
        echo "错误：ui/src-tauri/tauri.conf.json 中的 updater.pubkey 仍是占位符 —— 见 docs/desktop-update.md" >&2
        exit 1
    fi

    echo "==> 构建前端"
    (cd ui && bun install --frozen-lockfile && bun run build)

    echo "==> 工作区 fmt / clippy / test"
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace

    echo "==> Tauri 桌面壳 fmt / clippy / test"
    (cd ui/src-tauri && cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && cargo test)
}

cmd_windows() {
    local sign="${1:-auto}"
    local v do_sign attempt delay setup setup_name sig repo pub_date default_key_file
    v="$(read_version)"
    mkdir -p "${DIST_DIR}"

    echo "==> [Windows] 构建前端与 release 二进制 (v${v})"
    (cd ui && bun install --frozen-lockfile && bun run build)
    cargo build --release --locked -p lessord -p lessor-net -p lessorctl

    mkdir -p ui/src-tauri/binaries
    cp target/release/lessord.exe ui/src-tauri/binaries/lessord-x86_64-pc-windows-msvc.exe

    echo "==> [Windows] 打包 CLI 压缩包"
    rm -rf "${DIST_DIR}/win-cli" "${DIST_DIR}/lessor-${v}-x86_64-windows.zip"
    mkdir -p "${DIST_DIR}/win-cli"
    cp target/release/lessord.exe target/release/lessor-netcfg.exe target/release/lessorctl.exe "${DIST_DIR}/win-cli/"
    (cd "${DIST_DIR}/win-cli" && 7z a -y "../lessor-${v}-x86_64-windows.zip" lessord.exe lessor-netcfg.exe lessorctl.exe >/dev/null)
    rm -rf "${DIST_DIR}/win-cli"

    default_key_file="${TAURI_SIGNING_PRIVATE_KEY_PATH:-${HOME}/.tauri/lessor.key}"
    if [ "${sign}" != "off" ] && [ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" ] && [ -f "${default_key_file}" ]; then
        export TAURI_SIGNING_PRIVATE_KEY="$(cat "${default_key_file}")"
        export TAURI_SIGNING_PRIVATE_KEY_PASSWORD="${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}"
        echo "==> 已自动加载本机签名私钥：${default_key_file}"
    fi

    do_sign=0
    case "${sign}" in
        require)
            if [ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" ]; then
                echo "错误：缺少 TAURI_SIGNING_PRIVATE_KEY（且未找到 ${default_key_file}），见 docs/desktop-update.md" >&2
                exit 1
            fi
            do_sign=1
            ;;
        auto)
            if [ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" ]; then
                do_sign=1
            else
                echo "==> 警告：未检测到 TAURI_SIGNING_PRIVATE_KEY 或 ${default_key_file}，构建未签名 NSIS 安装程序（跳过 .sig 与 latest.json）"
            fi
            ;;
        off)
            echo "==> 已指定 sign=off，构建未签名 NSIS 安装程序（跳过 .sig 与 latest.json）"
            ;;
        *)
            echo "错误：无效的 sign 参数 '${sign}'，可选 auto | require | off" >&2
            exit 1
            ;;
    esac

    rm -f "${DIST_DIR}"/*-setup.exe "${DIST_DIR}"/*-setup.exe.sig "${DIST_DIR}/latest.json"
    rm -f ui/src-tauri/target/release/bundle/nsis/*-setup.exe ui/src-tauri/target/release/bundle/nsis/*-setup.exe.sig

    echo "==> [Windows] 打包 NSIS 桌面端安装程序"
    for attempt in 1 2 3; do
        if [ "${do_sign}" = "1" ]; then
            if (cd ui && bunx tauri build --bundles nsis); then break; fi
        else
            if (cd ui && bunx tauri build --bundles nsis --config '{"bundle":{"createUpdaterArtifacts":false}}'); then break; fi
        fi
        if [ "${attempt}" = "3" ]; then
            echo "错误：NSIS 桌面端打包连续 3 次失败" >&2
            exit 1
        fi
        delay=$((attempt * 15))
        echo "==> NSIS 打包第 ${attempt} 次失败，${delay}s 后重试"
        sleep "${delay}"
    done

    setup="$(ls ui/src-tauri/target/release/bundle/nsis/*_"${v}"_*-setup.exe | head -n1)"
    cp "${setup}" "${DIST_DIR}/"
    if [ "${do_sign}" = "1" ]; then
        cp "${setup}.sig" "${DIST_DIR}/"
        setup_name="$(basename "${setup}")"
        sig="$(cat "${setup}.sig")"
        repo="$(repo_slug)"
        pub_date="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        cat > "${DIST_DIR}/latest.json" <<JSON
{
  "version": "${v}",
  "notes": "lessor v${v}，变更见 CHANGELOG.md",
  "pub_date": "${pub_date}",
  "platforms": {
    "windows-x86_64": {
      "signature": "${sig}",
      "url": "https://github.com/${repo}/releases/download/v${v}/${setup_name}"
    }
  }
}
JSON
        python -c "import json; d=json.load(open('release-dist/latest.json', encoding='utf-8')); assert d['platforms']['windows-x86_64']['signature'], '签名为空'; print('latest.json ok, version=', d['version'])"
    fi
    ls -lh "${DIST_DIR}"
}

cmd_linux() {
    local v
    v="$(read_version)"
    if [ ! -f ui/dist/index.html ]; then
        echo "==> [Linux] 未检测到 ui/dist，先构建前端"
        (cd ui && bun install --frozen-lockfile && bun run build)
    fi

    echo "==> [Linux] 通过 Docker 容器构建 x86_64 release 二进制 (v${v})"
    rm -rf "${DIST_DIR}/linux-bin" "${DIST_DIR}/lessor-${v}-x86_64-linux.tar.gz"
    mkdir -p "${DIST_DIR}/linux-bin"
    (cd docker && docker compose -f compose.dev.yml --profile release run --rm release-linux)

    echo "==> [Linux] 打包 CLI 压缩包"
    tar -czf "${DIST_DIR}/lessor-${v}-x86_64-linux.tar.gz" -C "${DIST_DIR}/linux-bin" lessord lessor-netcfg lessorctl
    tar -tzf "${DIST_DIR}/lessor-${v}-x86_64-linux.tar.gz" | grep -qx 'lessorctl'
    ls -lh "${DIST_DIR}/lessor-${v}-x86_64-linux.tar.gz"
}

cmd_sbom() {
    local v out host_pwd
    v="$(read_version)"
    mkdir -p "${DIST_DIR}"
    out="${DIST_DIR}/lessor-v${v}.spdx.json"

    cleanup_sbom() { rm -f "${ROOT}/ui/yarn.lock"; }
    trap cleanup_sbom EXIT

    echo "==> [SBOM] 导出临时 ui/yarn.lock 供 syft 识别前端依赖"
    (cd ui && bun install --frozen-lockfile --yarn)

    echo "==> [SBOM] 生成 SPDX JSON (${out})"
    if command -v syft >/dev/null 2>&1; then
        syft dir:. \
            --exclude '**/target/**' \
            --exclude '**/node_modules/**' \
            --exclude './release-dist/**' \
            --exclude '**/.git/**' \
            -o "spdx-json=${out}"
    else
        host_pwd="$(pwd -W 2>/dev/null || pwd)"
        MSYS_NO_PATHCONV=1 docker run --rm \
            -v "${host_pwd}:/src:ro" \
            anchore/syft:latest dir:/src \
            --exclude '**/target/**' \
            --exclude '**/node_modules/**' \
            --exclude './release-dist/**' \
            --exclude '**/.git/**' \
            -o spdx-json > "${out}"
    fi

    test -s "${out}"
    grep -q '"name": *"tokio"' "${out}" || { echo "错误：SBOM 里没有 Rust 依赖" >&2; exit 1; }
    grep -q '"name": *"svelte"' "${out}" || { echo "错误：SBOM 里没有前端依赖" >&2; exit 1; }
    pkg_count="$(python -c "import json; print(len(json.load(open('release-dist/lessor-v${v}.spdx.json', encoding='utf-8')).get('packages', [])))" 2>/dev/null || grep -c '"SPDXID": *"SPDXRef-Package' "${out}")"
    echo "==> SBOM 校验通过，包数：${pkg_count}"
    cleanup_sbom
    trap - EXIT
}

cmd_docker() {
    local hub_user="${1:-willdockerhub}"
    local acr_registry="${2:-registry.cn-shenzhen.aliyuncs.com}"
    local acr_namespace="${3:-willspace}"
    local v img_hub img_acr
    v="$(read_version)"

    test -f "${DIST_DIR}/linux-bin/lessord" || { echo "错误：缺少 ${DIST_DIR}/linux-bin/lessord，请先执行 just release-linux" >&2; exit 1; }
    test -f "${DIST_DIR}/linux-bin/lessor-netcfg" || { echo "错误：缺少 ${DIST_DIR}/linux-bin/lessor-netcfg，请先执行 just release-linux" >&2; exit 1; }

    cleanup_docker() { rm -f "${ROOT}/docker/lessord" "${ROOT}/docker/lessor-netcfg"; }
    trap cleanup_docker EXIT

    cp "${DIST_DIR}/linux-bin/lessord" "${DIST_DIR}/linux-bin/lessor-netcfg" "${ROOT}/docker/"
    img_hub="${hub_user}/lessord"
    img_acr="${acr_registry}/${acr_namespace}/lessord"

    echo "==> [Docker] 构建并推送镜像到 Docker Hub 与阿里云 ACR (${img_hub}:${v}, ${img_acr}:${v})"
    # 使用 buildx --push 并关闭 provenance/sbom：避免 OCI attestation index 兼容问题，
    # 且 BuildKit 直接分块推送比 Docker Desktop containerd 单次 PUT 更抗网络抖动。
    local target_img attempt
    for target_img in "${img_hub}" "${img_acr}"; do
        for attempt in 1 2 3; do
            if docker buildx build --provenance=false --sbom=false --platform linux/amd64 \
                -f docker/Dockerfile.dist \
                -t "${target_img}:${v}" -t "${target_img}:latest" \
                --push docker/; then
                break
            fi
            if [ "${attempt}" = "3" ]; then
                echo "错误：推送镜像 ${target_img}:${v} 连续 3 次失败" >&2
                exit 1
            fi
            echo "==> 推送 ${target_img}:${v} 第 ${attempt} 次失败，10s 后重试"
            sleep 10
        done
    done
    cleanup_docker
    trap - EXIT
}

cmd_publish() {
    if [ -n "$(git status --porcelain)" ]; then
        echo "错误：工作区有未提交改动，请先提交后再发布" >&2
        git status -s >&2
        exit 1
    fi

    local v tag linux_tar win_zip setup_exe sbom repo notes_file tag_commit head_commit
    v="$(read_version)"
    tag="v${v}"
    linux_tar="${DIST_DIR}/lessor-${v}-x86_64-linux.tar.gz"
    win_zip="${DIST_DIR}/lessor-${v}-x86_64-windows.zip"
    setup_exe="$(ls "${DIST_DIR}"/*_"${v}"_*-setup.exe 2>/dev/null | head -n1 || true)"
    sbom="${DIST_DIR}/lessor-${tag}.spdx.json"

    test -f "${linux_tar}" || { echo "错误：缺 Linux 压缩包 ${linux_tar}" >&2; exit 1; }
    test -f "${win_zip}"   || { echo "错误：缺 Windows 压缩包 ${win_zip}" >&2; exit 1; }
    test -n "${setup_exe}" || { echo "错误：缺桌面端 NSIS 安装程序" >&2; exit 1; }
    test -f "${sbom}"      || { echo "错误：缺 SBOM ${sbom}" >&2; exit 1; }
    tar -tzf "${linux_tar}" | grep -qx 'lessorctl' || { echo "错误：Linux 压缩包缺 lessorctl" >&2; exit 1; }
    7z l -ba "${win_zip}" | grep -q 'lessorctl\.exe' || { echo "错误：Windows 压缩包缺 lessorctl.exe" >&2; exit 1; }

    local assets=("${linux_tar}" "${win_zip}" "${setup_exe}" "${sbom}")
    if [ -f "${DIST_DIR}/latest.json" ]; then
        test -f "${setup_exe}.sig" || { echo "错误：存在 latest.json 但缺少 ${setup_exe}.sig" >&2; exit 1; }
        assets+=("${setup_exe}.sig" "${DIST_DIR}/latest.json")
    fi

    if git rev-parse -q --verify "refs/tags/${tag}" >/dev/null; then
        tag_commit="$(git rev-list -n 1 "${tag}")"
        head_commit="$(git rev-parse HEAD)"
        if [ "${tag_commit}" != "${head_commit}" ]; then
            echo "错误：标签 ${tag} 已存在且未指向当前 HEAD (${head_commit})" >&2
            exit 1
        fi
    else
        echo "==> 创建附注标签 ${tag}"
        git tag -a "${tag}" -m "release ${tag}"
    fi

    echo "==> 推送提交与标签 ${tag} 到 origin"
    git push origin HEAD
    git push origin "${tag}"

    repo="$(repo_slug)"
    notes_file="${DIST_DIR}/release-notes-${tag}.md"
    cat > "${notes_file}" <<EOF
前后端一体的跨平台 DHCP 服务器。界面已打进 \`lessord\` 二进制，一个文件即可运行。

## 镜像

\`\`\`
docker pull willdockerhub/lessord:${v}
docker pull registry.cn-shenzhen.aliyuncs.com/willspace/lessord:${v}
\`\`\`

容器里发 DHCP 要 \`--network host\`（广播过不了 NAT）；管理接口记得 \`--http 0.0.0.0:8080\`（公网/局域网暴露时请配合 \`--token\`）才能从容器外访问。

## 本次变化

见 [CHANGELOG](https://github.com/${repo}/blob/${tag}/CHANGELOG.md)。
验收证据（每个里程碑是怎么证明做完的）在 [ROADMAP-done](https://github.com/${repo}/blob/${tag}/ROADMAP-done.md)。

## 已知边界

- macOS 上无法做收包隔离（已支持 IPv4 与 DHCPv6）。
- 安装程序没有 Windows 代码签名，Windows 会弹 SmartScreen —— 点"更多信息 → 仍要运行"。被 EDR 直接拦死时改用下面的命令行压缩包。
EOF

    if [ ! -f "${DIST_DIR}/latest.json" ]; then
        cat >> "${notes_file}" <<EOF
- 本版本通过本地发布流程构建且未附带桌面端自动更新签名（\`.sig\` / \`latest.json\`），桌面端升级请下载下方 NSIS 安装程序手工覆盖安装。
EOF
    fi

    echo "==> 发布 GitHub Release ${tag}"
    gh release create "${tag}" "${assets[@]}" --title "${tag}" --notes-file "${notes_file}"
    rm -f "${notes_file}"
}

cmd_all() {
    local sign="${1:-auto}"
    rm -rf "${DIST_DIR}"
    cmd_check
    cmd_windows "${sign}"
    cmd_linux
    cmd_sbom
    cmd_docker
    cmd_publish
}

subcmd="${1:-}"
shift || true
case "${subcmd}" in
    check)   cmd_check "$@" ;;
    windows) cmd_windows "$@" ;;
    linux)   cmd_linux "$@" ;;
    sbom)    cmd_sbom "$@" ;;
    docker)  cmd_docker "$@" ;;
    publish) cmd_publish "$@" ;;
    all)     cmd_all "$@" ;;
    *)
        echo "用法: $0 {check|windows|linux|sbom|docker|publish|all} [args...]" >&2
        exit 2
        ;;
esac
