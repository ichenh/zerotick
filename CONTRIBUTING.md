# Contributing

感谢你对 ZeroTick 的关注。

## 开始之前

- 请先阅读 [README.md](README.md)（[中文版](README.zh-CN.md)）了解项目定位与构建方式
- 版本与 Agent 约定见 [AGENTS.md](AGENTS.md)
- 变更记录请写入 [CHANGELOG.md](CHANGELOG.md)（[Keep a Changelog](https://keepachangelog.com/) 格式）

## 开发环境

- Windows 10 / 11（x64）
- Rust 1.85+
- Node.js 22 LTS+
- Microsoft C++ Build Tools（“使用 C++ 的桌面开发”）与 WebView2

```powershell
git clone https://github.com/ichenh/zerotick.git
cd zerotick
npm ci
npm run tauri dev
```

提交前建议执行：

```powershell
npm run build
npm run check:release
cargo test --manifest-path src-tauri/Cargo.toml
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
```

## 修订记录

每轮完成的修改使版本末位增加 1。同一轮的检查、返修和重新打包沿用本轮编号。开发版本可合并发布，正式发布以 GitHub Releases 为准。

以下九轮修改以已发布的 `v0.2.12`（`26c3015`）为起点，合并交付于 `v0.2.21`。前八轮依据完成记录补记，未留存各轮独立的 Git 快照。可直接检出的是基线和合并交付版本。

| 开发版本 | 本轮主要修改 |
| --- | --- |
| 0.2.13 | 全项目复审，修正诊断误判、操作范围和并发控制 |
| 0.2.14 | USB 拓扑、BitLocker 和 VPN 原生诊断 |
| 0.2.15 | USB 格式化、占用程序识别与关闭请求、安全弹出原生化 |
| 0.2.16 | 清理其余 PowerShell 调用，调整诊断、开发启动和发布流程 |
| 0.2.17 | 隔离默认音频切换兼容接口，增加 Windows 声音设置入口 |
| 0.2.18 | 完善 Windows 10/11 音频切换与 USB 异常处理，扩大模拟测试 |
| 0.2.19 | 跨版本原生功能复审，补充多网卡、设备状态和面板交互测试 |
| 0.2.20 | 声卡延迟回读、UASP 识别、格式化目标复核与弹出验证 |
| 0.2.21 | 原生音量步进、默认角色并发保护、复合存储拓扑与特殊分区保护 |

## Release

维护者发版步骤：

1. 在 `CHANGELOG.md` 填写新版本段落（`## [x.y.z] - YYYY-MM-DD`）
2. 同步 bump `package.json`、`package-lock.json`、`src-tauri/Cargo.toml`、`src-tauri/Cargo.lock`、`src-tauri/tauri.conf.json` 中的版本号
3. 运行 `npm run check:release`，确认版本、锁文件与 CHANGELOG 一致
4. 确认已提交 `app-icon.png` 或 `src-tauri/icons/`
5. 合并并 **推送到 `main`**

推送后 [Release 工作流](.github/workflows/release.yml) 会：

- 读取 `package.json` 版本（如 `0.2.1` → 标签 `v0.2.1`）
- 若该标签已存在则跳过（同版本不会重复发布）
- 否则运行版本与语言门禁、测试、严格 Clippy 和 `npm run tauri build`，将 NSIS `.exe` 与 MSI 上传到 GitHub Releases

也可在 GitHub Actions 页面手动 **Run workflow** 触发发布（仍受「标签已存在则跳过」规则约束）。

## Pull Request

1. Fork 本仓库并基于 `main` 创建分支
2. 保持 diff 聚焦，遵循现有代码风格
3. 在 CHANGELOG 的 `[Unreleased]` 下简要说明变更
4. 如涉及用户可见行为，同步更新中英文 README 或相关文案

## 报告问题

在 [Issues](https://github.com/ichenh/zerotick/issues) 中请尽量包含：

- Windows 版本
- ZeroTick 版本
- 复现步骤
- 相关高级信息或日志（`%APPDATA%\com.zerotick.desktop\zerotick_debug.log`）
- 公开提交前请移除个人路径、设备实例 ID 等敏感信息

## 许可证

贡献的代码以 [MIT](LICENSE) 许可证发布。
