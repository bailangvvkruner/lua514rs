local log = 0
local t = setmetatable({1,2,3}, {__newindex=function(t,k,v) log=log+1; rawset(t,k,v*10) end})
local i = 0
while i < 3 do
  local x = t[1]
  t[5] = i
  i = i + 1
end
print(t[5], log)
local t2 = setmetatable({1,2,3}, {__newindex=function(t,k,v) log=log+1 end})
local j = 0
while j < 3 do
  local y = t2[1]
  t2[5] = j
  j = j + 1
end
print(t2[5], log)
