# 对抗/回归测试说明

本目录包含 10 个用于检查 JIT 正确性边界与解释器语义一致性的 Lua 脚本。它们覆盖元表变化、表结构/形状变化、NaN 与大整数键、整型钉位 GPR 循环、常量键 CSE、动态步长 for 循环等容易在优化中出错的场景。每个测试都应分别用 JIT 与 `LUA514RS_NOJIT=1` 解释器运行，并对输出（归一化地址后）做逐行对比。

## 1. 测试列表

| 文件 | 主要覆盖内容 |
|---|---|
| `adv1.lua` | 基础对抗用例：表的 `__index` 元方法及元表切换/清除；缺失键、插入、删除、哈希扩容；NaN 经表字段读写；负步长/小数步长数值 for；表从全数值 shape 切换到含非数值字段再切回；while 循环；失败的分组 Get 覆盖已缓存寄存器。 |
| `adv2.lua` | 在 `adv1` 基础上大量使用 `pcall` 包裹并检查错误返回；空表 `__index` 元方法；`__newindex` 写路径与 `rawset`；表键增删/扩容；NaN 读写与 `x==x` 判定；负/小数/零步长 for；非数值 shape 失效与哈希扩容后的数值覆盖；dirty cached register 被失败 Get 覆盖；`t.v` 写入数字/字符串/表/nil 后读取与算术错误。 |
| `adv3.lua` | 表字段写入不同类型值（数字、字符串、nil、表）后的 `pcall` 算术行为；带 `__index` 元方法、清除字段后再清除元表的连续循环读取，检查 JIT 快路径不会绕过元方法或残留旧缓存。 |
| `adv_52.lua` | `2^52` 边界键：在循环中反复建表、写键 `2^52` 再读回；解释器顶层读取；`2^50..2^54` 大整数键的写入/读取一致性，检查整数/浮点键转换与数组/哈希边界。 |
| `adv_bigkey.lua` | 大整数键与有符号零：`2^53`、`2^54`、`-2^53`、`2^63`、`-0.0`/`0.0` 的建表读写；验证 `-0.0` 与 `0.0` 是同一键；`2^50..2^62` 循环键访问与累加，检查大数键哈希/探测和 `t[k]` 读回。 |
| `adv_gpr.lua` | 通用 while 循环整型钉位（`int_pins`）压力测试：交换循环中途插入哈希字段/制造数组空洞；哈希部分键交换；超出 `2^52` 范围的键触发 deopt 并保持 double 正确性；循环中 j 变成非整数；带 `__index`/`__newindex` 元方法表的慢路径 helper 调用；三个整型 phi 但仅两个可钉位；负值/零长度循环；最后输出 `done`。 |
| `adv_mtloop.lua` | 循环内同时读取数组元素并写入带 `__newindex` 元方法的表，检查零键/表布局优化后的 JIT 快路径不会绕过元表写语义（分别覆盖 `__newindex` 实际 `rawset` 与只计数两种元方法）。 |
| `adv_nilmeta.lua` | 写入 `nil` 必须删除键，使后续读取继续触发 `__index`：数字键 `0` 在循环中反复置 nil 后读取；`__index` 内部 `rawset` 修改表；字符串键 `x` 反复置 nil；带 `__newindex` 的字符串键 nil 写入/删除；验证 `rawget` 与元方法计数。 |
| `adv_rkcse.lua` | 常量键 `GetTableRK` 的 CSE 不得绕过 `__index` 元方法及其副作用：代理表 `proxy[0]` 反复读取与写入；已有键表在中间插入另一张带 `__newindex` 的表写操作；`false`/`true` 值与 nil 空洞；元方法动态改变表内容（`rawset(t,0,5)`）后 `dyn[0]=nil` 再读取。 |
| `steptest.lua` | 动态步长数值 for：`f/g` 中步长由条件分支决定为 `1` 或 `-1`；`h` 循环反复调用它们，检查 JIT 预头常量追踪不会把条件步长误判为常量 `1.0`，并覆盖正/负步长循环次数与累加结果。 |

## 2. JIT vs NOJIT 输出对比

在仓库根目录构建并运行。输出中的 `0x...` 地址（如表/函数指针）需要归一化后再比较；`LUA514RS_NOJIT=1` 禁用 JIT，只走解释器：

```bash
cd /path/to/lua514rs
cargo build --release

norm() { sed -E 's/0x[0-9a-fA-F]+/0xADDR/g'; }

for t in bench/tests/*.lua; do
  echo "== $t =="
  ./target/release/lua514rs "$t" > /tmp/lua514rs.jit.out
  LUA514RS_NOJIT=1 ./target/release/lua514rs "$t" > /tmp/lua514rs.nojit.out
  diff -u <(norm < /tmp/lua514rs.nojit.out) <(norm < /tmp/lua514rs.jit.out)
done
```

若某个测试退出码非 0 或 `diff` 有输出，即视为失败；可单独运行某个文件排查：

```bash
./target/release/lua514rs bench/tests/adv_gpr.lua
LUA514RS_NOJIT=1 ./target/release/lua514rs bench/tests/adv_gpr.lua
```

说明：

- 对比目标是同一份 `lua514rs` 在 JIT 与 NOJIT 下的输出完全一致；如需与官方 LuaJIT 对照，可用 `luajit bench/tests/<file>.lua`，但不同实现对错误消息/地址/数字格式的文本可能不同，应关注语义结果而非逐字节格式。
- Lua 5.1 中 `collectgarbage()` 必须带参数（例如 `collectgarbage("collect")`），不能空参调用；编写自定义回归脚本时请遵守这一点。
- 回归测试之外，可配合 `LUA514RS_FDBG=1`、`LUA514RS_CDBG=1` 观察 deopt 或循环分析过程；这些调试变量会向 stderr 输出信息，不改变 stdout。
