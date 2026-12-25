local function f9(t, v)
  t.v = v
  local y = (t.v or 0) + 1
  return y
end
local z={}
for i=1,6 do print(pcall(f9, z, i)) end
print(pcall(f9,z,"abc"))
print(pcall(f9,z,nil))
print(pcall(f9,z,{}))
local function f10(t)
  local s=0
  for i=1,4 do
    local a = t.a
    local b = t.b
    s = s + a*2 + b*3
  end
  return s
end
local tt={a=1,b=2}
for i=1,5 do print(pcall(f10,tt)) end
setmetatable(tt,{__index=function(_,k) return 5 end})
tt.a=nil; tt.b=nil
for i=1,5 do print(pcall(f10,tt)) end
setmetatable(tt,nil)
for i=1,5 do print(pcall(f10,tt)) end
