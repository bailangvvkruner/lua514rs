-- big keys + signed zero, JIT vs NOJIT compared externally
local function trial(k, v)
  local t = {}
  t[k] = v
  return t[k]
end
local s = 0
for r = 1, 300 do
  s = s + trial(2^53, 1) + trial(2^54, 2) + trial(-(2^53), 3) + trial(2^63, 4) + trial(-0.0, 5) + trial(0.0, 6)
end
print(s)
local t = {}
t[-0.0] = 7
print(t[0.0], t[-0.0])
t[0.0] = 8
print(t[-0.0], t[0.0])
t[2^53] = 9
print(t[2^53], t[9007199254740992])
for e = 50, 62 do
  local tt = {}
  tt[2^e] = e
  local acc = 0
  for r = 1, 200 do acc = acc + (trial(2^e, e) or -1) end
  print(e, tt[2^e], acc)
end
