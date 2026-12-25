# lua514rs perf 火焰图

> 说明：本目录保存的是 **2026-12-24 的历史火焰图快照**，未按后续（含第十轮）最终二进制重新采集。下面的热点摘要描述采集当时的状态；最新同轮性能、GC 变化与优化里程碑见 [`../../docs/PERFORMANCE.md`](../../docs/PERFORMANCE.md) 和 [`../../docs/LUAJIT_ARENA_REPORT.md`](../../docs/LUAJIT_ARENA_REPORT.md) 第 7/8 节。

环境：2026-12-24，宿主机 Debian 12，`perf 6.1.195`（用户态 cycles:u），
`perf record -F 999 --call-graph dwarf,16384`；`lua514rs` 通过 `LUA514RS_PERFMAP=1`
在 `/tmp/perf-<pid>.map` 注册 JIT/leaf 代码区间，因此 JIT 帧可被 perf/flamegraph 解析。

文件：
- `combined-all-benches.{svg,png,folded}`：6 项基准合并火焰图（按各次运行绝对 cycles 累计）
- `<bench>.{svg,png,folded}`：单项火焰图（spectral-norm / n-body / mandelbrot / fannkuch-redux / binary-trees / nsieve）
- 原始 `perf.data` 未保留（体积大），可按下方命令重建

## 热点摘要

（2026-12-24 历史快照；后续优化后的数据以 `docs/PERFORMANCE.md` 为准）

- **spectral-norm**：全部时间在 JIT。
  - `lua514rs_jit_L9_p3_c33`（Atv）41.2%
  - `lua514rs_jit_L2_p3_c33`（Av）39.9%
  - `lua514rs_leaf_L1_p2_c16`（A 数值叶）18.8%（优化前 24.7%）
- **n-body**：`advance`（L20_p3_c129）占 99.0% 路径，几乎 100% JIT；
  内联 `math.sqrt` 后原 ~9.9% 的 C 调用链已降至 ~0.2%。
- **fannkuch-redux**：100% 在单个 JIT 函数 `fannkuch`（L1_p1_c179）。
- **mandelbrot**：99.7% 在主 chunk JIT（L0_p0_c113）；未定型算术缓存化后
  总 cycles 从 2.11e9 降到 1.40e9。
- **nsieve**：`nsieve` JIT 99.8%；`jit_get_table_raw` 约 4.2%，
  表写 helper 已被常量键/append 快路径消除。
- **binary-trees**：GC/分配仍主导：`collect_garbage_inner` 路径 50.9%、
  libc `malloc/free` 等 30.7%、`jit_new_table` 路径 55.7%；
  `jit_call` 约 16.7%（BottomUpTree/ItemCheck 因含 deopt guard 变为非 clean，
  递归调用经 Rust helper 进入，但原生 JIT 本体仍显著加速）；
  显式 `collectgarbage("collect")` 约 16.6%。

> 第十轮优化后，`binary-trees` 的 GC 热点已迁移为稠密 bitmap 标记（约 47 ms）
> 与只扫死亡位、不触碰存活对象的 sweep（约 7.4 ms）；该变化不在上述旧火焰图中。

## 复现

在仓库根目录执行（需要 FlameGraph 工具集中的 `stackcollapse-perf.pl` 与 `flamegraph.pl` 在 `PATH` 中）：

```bash
cargo build --release
export LUA514RS_PERFMAP=1
perf record -e cycles:u -F 999 --call-graph dwarf,16384 -o /tmp/bt.data -- \
  ./target/release/lua514rs bench/binary-trees.lua
perf script -i /tmp/bt.data | stackcollapse-perf.pl > /tmp/binary-trees.folded
flamegraph.pl --title="lua514rs binary-trees" /tmp/binary-trees.folded > /tmp/binary-trees.svg
```

如需将结果写入本目录，可将输出重定向到 `bench/flamegraphs/` 下的对应文件；重新采集会产生与当前快照不同的结果。
