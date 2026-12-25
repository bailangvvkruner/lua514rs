-- Storing nil must remove the key so __index is still consulted on later Gets.
local function mk() return setmetatable({}, {__index=function(t,k) rawset(t,0,5); return 5 end}) end
local z = 0
for i = 1, 20 do
  local d = mk()
  d[0] = nil
  if d[0] ~= 0 then z = z + d[0] + d[0] end
end
print(z)
local cnt = 0
local dyn = setmetatable({}, {__index = function(t,k) cnt=cnt+1; rawset(t, 0, 5); return 5 end})
for i = 1, 30 do
  dyn[0] = nil
  local a = dyn[0]
  print(i, a, cnt, rawget(dyn,0))
end
-- string keys
local scnt = 0
local s = setmetatable({x = 1}, {__index = function(t,k) scnt = scnt + 1; return 42 end})
for i = 1, 25 do
  s.x = nil
  s.x = nil
  print(i, s.x, scnt, rawget(s, "x"))
  s.x = i
end
-- string key with __newindex involvement
local ncnt = 0
local n = setmetatable({a = 3}, {__newindex = function(t,k,v) ncnt = ncnt + 1; rawset(t,k,v) end})
for i = 1, 15 do
  n.a = nil
  n.a = nil
  print("n", i, n.a, ncnt, rawget(n, "a"))
  if i % 2 == 0 then n.b = i else n.b = nil end
end
for i = 1, 15 do print("m", i, n.b, ncnt) end
