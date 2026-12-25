local function f(cond)
  local s = -1
  if cond then s = 1 end
  local n = 0
  for i = 1, 10, s do n = n + 1 end
  return n
end
local function g(cond)
  local s = 1
  if cond then s = -1 end
  local n = 0
  for i = 10, 1, s do n = n + 1 end
  return n
end
local function h()
  local t = 0
  for k = 1, 100 do t = t + f(false) + g(false) + f(true) + g(true) end
  return t
end
print(f(false), g(false), f(true), g(true))
print(h())
