-- Constant-key Get CSE must not bypass __index/metamethod side effects.
local out = {}
local reads = 0
local proxy = setmetatable({}, {__index = function(t, k) reads = reads + 1; return k + 10 end})
local s = 0
for i = 1, 200 do
  if proxy[0] ~= 0 then
    local a = proxy[0]
    local b = proxy[0] + 1
    s = s + a + b
    proxy[1] = i
    s = s + proxy[0]
  end
end
out[#out+1] = s .. ":" .. reads
-- present key + metamethod on another table in between
local t = {[0] = 7}
local side = 0
local mt2 = setmetatable({}, {__newindex = function(t2,k,v) side = side + 1; rawset(t2,k,v) end})
local u = 0
for i = 1, 100 do
  if t[0] ~= 0 then
    local k = t[0] + 1
    mt2[1] = i
    u = u + t[0] + k
  end
end
out[#out+1] = u .. ":" .. side
-- false/true values and nil holes
local h = {[0] = false}
local w = 0
for i = 1, 50 do
  if h[0] == false then
    local a = h[0]
    h[1] = i
    w = w + (a and 1 or 2) + (h[0] and 1 or 2)
  end
end
out[#out+1] = w
-- metamethod changing table contents
local dyn = setmetatable({}, {__index = function(t,k) rawset(t, 0, 5); return 5 end})
local z = 0
for i = 1, 20 do
  dyn[0] = nil
  if dyn[0] ~= 0 then z = z + dyn[0] + dyn[0] end
end
out[#out+1] = z
for _, v in ipairs(out) do print(v) end
