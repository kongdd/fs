# 脚本

从仓库根目录运行。基准测试需要 Unix，`config.py`、`updatedb.py unchanged` 和发布打包需要 Python 3.11+。各命令均支持 `--help`。

## benchmarks/

| 入口 | 用途 |
| --- | --- |
| `updatedb.py init / diff / unchanged` | 对比新旧版本：首次建库、增删改名、无变化更新 |
| `search.py --files / --root` | 用合成文件或只读真实目录测试建库和查询 |
| `config.py --config` | 按配置选取一个索引，对比 Rust 与 plocate |
| `plocate.py everything / workload` | 对比 Everything 与 plocate，或在已有索引上测查询和更新 |

除 `plocate.py workload` 外，均使用临时数据库。`workload` 默认只查询，**`--update` 和 `--folder` 会写入配置指定的数据库**。`common.py` 是共享模块。

```sh
cargo build --release --bin fs
python3 scripts/benchmarks/updatedb.py diff --before /tmp/fs-before
python3 scripts/benchmarks/search.py --files 100000 --native-only
python3 scripts/benchmarks/plocate.py workload --config config/updatedb_nas.toml --query soil
```

## 发布打包

`release_package.py TARGET` 仅打包已编译二进制，默认读取 `target/TARGET/release/fs`，支持 `CARGO_TARGET_DIR` 和 `--out`。

```sh
cargo build --release --bin fs --target aarch64-apple-darwin
python3 scripts/release_package.py aarch64-apple-darwin
```

## 辅助工具

- `setup-plocate.py`：Linux 私有 plocate 工具，仅在显式选择 plocate 引擎时需要。
- `index-and-count.sh`：更新当前配置的索引，再显示目录排行；通过 `FS_CONFIG` 指定配置。
