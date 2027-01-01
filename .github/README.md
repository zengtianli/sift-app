# Sift: fast file search by name for Mac

**English** · [中文说明](../README.md) · [Full documentation](../README_EN.md)

A native macOS file search app. It indexes file names and shows results as you type, in a window or from the `sift` command.

<p align="center"><img src="../docs/media/demo-en.gif" width="800" alt="Sift: file-name results as you type, then narrow them down"></p>

## Install

Download the DMG from the [latest release](https://github.com/zengtianli/sift-app/releases/latest), or with the [GitHub CLI](https://cli.github.com):

```bash
gh release download -R zengtianli/sift-app -p '*.dmg'
```

Open the DMG and drag Sift to Applications. macOS 14 or later, Apple Silicon. Signed with a Developer ID and notarized by Apple. To search protected folders, give it Full Disk Access. The interface is available in English and Chinese.

## What it does

- Narrow by folder, size, date or case. Move through results with the keyboard.
- Quick Look, reveal in Finder, or move to Trash from the list.
- The index follows file changes as they happen. It holds names only, never file contents.
- `sift search readme --limit 20 --json` gives scripts the same results.

[Website](https://app-mac-sift.tianli.cyou/) (Chinese) · [Releases](https://github.com/zengtianli/sift-app/releases) · [Report an issue](https://github.com/zengtianli/sift-app/issues)

Made by [Tianli Zeng](https://tianli.cyou/en)

MIT license. The Rust index is based on [Cardinal](https://github.com/cardisoft/cardinal), also MIT; see [THIRD-PARTY-NOTICES.md](../THIRD-PARTY-NOTICES.md).
