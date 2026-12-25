-- int-pin loops (general while with i/j phis) under stress
-- 1. array swap loop with shape changes mid-run
local function f1(n)
  local t = {}
  for i = 0, n-1 do t[i] = n-1-i end
  local s = 0
  for flip = 1, 200 do
    local i, j = 0, n-1
    while i < j do
      t[i], t[j] = t[j], t[i]
      i = i + 1; j = j - 1
    end
    if flip == 100 then t.extra = 42 end          -- metamorphose table mid-loop (hash insert)
    if flip == 150 then t[3] = nil end            -- make a hole (key falls to hash/nil)
    for k = 0, n-1 do s = s + (t[k] or 0) end
  end
  return s, t.extra or -1, t[3] or -2
end
print(f1(10))
-- 2. hash-part keys in swap loop (indices > array len via nil holes)
local function f2(n)
  local t = {}
  for i = 0, n-1 do t[i] = i * 3 end
  t[1] = nil; t[7] = nil   -- holes force hash/nil paths for those keys
  local s = 0
  for flip = 1, 100 do
    local i, j = 0, n-1
    while i < j do
      local a, b = t[j], t[i]
      t[i] = b; t[j] = a
      i = i + 1; j = j - 1
    end
    for k = 0, n-1 do s = s + (t[k] or 0) end
  end
  return s
end
print(f2(10))
-- 3. keys beyond 2^52 range guard must deopt correctly (values stay correct doubles)
local function f3()
  local t = {}
  for i = 0, 9 do t[i] = i end
  local base = 2 ^ 53
  local s = 0
  for rep = 1, 50 do
    local i, j = 0, 9
    while i < j do
      local k = base + i
      t[k] = i + rep         -- keys huge (collide in double space like interp)
      s = s + (t[k] or 0)
      i = i + 1; j = j - 1
    end
  end
  return s
end
print(f3())
-- 4. non-integer values appearing in pinned-phis loop var via string field
local t = {}
for i = 0, 9 do t[i] = i end
local function f4(bad)
  local i, j = 0, 9
  local s = 0
  while i < j do
    s = s + t[i] + t[j]
    if bad and i == 3 then j = j - 0.5 end   -- j becomes non-integer mid-loop
    t[i], t[j] = t[j], t[i]
    i = i + 1; j = j - 1
  end
  return s
end
print(f4(false), f4(true))
-- 5. metamethod table in swap loop (slow paths with helpers)
local mt = { __index = function(tb, k) return 1000 + k end,
             __newindex = function(tb, k, v) rawset(tb, k, v * 2) end }
local function f5(n)
  local t = setmetatable({}, mt)
  for i = 0, n-1 do rawset(t, i, n-1-i) end
  local s = 0
  for flip = 1, 50 do
    local i, j = 0, n-1
    while i < j do t[i], t[j] = t[j], t[i]; i = i + 1; j = j - 1 end
    for k = 0, n-1 do s = s + t[k] end
  end
  return s
end
print(f5(8))
-- 6. three int phis (only 2 pins) + string field access in same loop body
local function f6(n)
  local t = { tag = "x" }
  for i = 0, n-1 do t[i] = i end
  local s = 0
  for rep = 1, 100 do
    local i, j, m = 0, n-1, 0
    while i < j do
      t[i], t[j] = t[j], t[i]
      m = m + t[m]           -- third counter-index, stays unpinned
      i = i + 1; j = j - 1
      if i > 4 then break end
    end
    s = s + #t.tag
  end
  return s
end
print(f6(10))
-- 7. negative / zero-length loops
local function f7()
  local t = {5, 6, 7}
  local i, j = 5, 1
  local c = 0
  while i < j do c = c + 1; i = i + 1; j = j - 1 end
  local i2, j2 = -3, -8
  while i2 < j2 do c = c + 1; i2 = i2 + 1; j2 = j2 - 1 end
  local i3, j3 = 0, 0
  while i3 < j3 do c = c + 1; i3 = i3 + 1; j3 = j3 - 1 end
  return c
end
print(f7())
print("done")
