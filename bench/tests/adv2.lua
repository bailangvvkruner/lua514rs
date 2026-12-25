local function pr(...) print(...) end
-- metamethod __index with empty raw table
local function f1(t)
  local s = 0
  for i=1,8 do
    local a, b = t.x, t.y
    s = s + a*2 + b*3
  end
  return s
end
local t={}
setmetatable(t, {__index=function(_,k) return k=="x" and 10 or 20 end})
pr("f1 meta", pcall(f1,t))
setmetatable(t, nil); t.x=1; t.y=2
pr("f1 plain", pcall(f1,t))
setmetatable(t, {__index=function(_,k) return k=="x" and 10 or 20 end}); t.x=nil; t.y=nil
pr("f1 meta2", pcall(f1,t))
-- __newindex on Set path
local log={}
local function f1s(t)
  local s=0
  for i=1,5 do
    local a=t.x
    t.x = a + i
    s = s + a
  end
  return s
end
local u=setmetatable({}, {__newindex=function(tt,k,v) log[#log+1]=k..":"..v; rawset(tt,k,v) end})
pr("f1s", pcall(f1s,u), #log, log[1], log[#log])

-- missing keys / insertion / deletion
local function f2(t)
  local s = 0
  for i=1,6 do
    local a = t.a or 0
    local b = t.b or 0
    s = s + a*2 + b*3
  end
  return s
end
local v = {}
pr("f2 empty", f2(v))
v.a=1; v.b=2
pr("f2 added", f2(v))
v.a=nil
pr("f2 deleted", f2(v))
for i=1,20 do v["k"..i]=i end
pr("f2 resize", f2(v), v.a, v.b)
v.a=7
pr("f2 readd", f2(v))

-- NaN dirty stores/loads
local function f3(t)
  local s = 0
  for i=1,10 do
    t.x = t.x + 0
    t.y = t.y * 1
    s = s + (t.x == t.x and 1 or 100)
  end
  return s, t.x, t.y
end
local n = {x=0/0, y=1}
local s,x,y = f3(n); pr("f3 nan", s, x==x, y)
n.x=3; n.y=0/0
local s2,x2,y2 = f3(n); pr("f3 nan2", s2, x2, y2==y2)

-- negative steps
local function f4(a,b,c)
  local n=0; local s=0
  for i=a,b,c do n=n+1; s=s+i end
  return n,s
end
pr("f4", f4(10,1,-2), f4(0,-5,-0.5), f4(1,5,2))
pr("f4 bad", pcall(f4,1,5,0))

-- allnum -> nonnum -> numeric shape invalidation
local function f5(t,flag)
  local s=0
  for i=1,5 do
    if flag then t.z="s" else t.z=i end
    local a=t.x+1
    s=s+a
  end
  return s
end
local w={x=10}
pr("f5", pcall(f5,w,false))
pr("f5b", pcall(f5,w,true))
pr("f5c", pcall(f5,w,false))
pr("f5z", w.z)
-- numeric overwrite after nonnum resets shape? should stay nonnum-safe
for i=1,30 do w["q"..i]=i end
pr("f5resize", pcall(f5,w,false), w.z)
w.z=99
pr("f5num", pcall(f5,w,false), w.z)

-- while loop
local x=0; while x<3 do x=x+1 end; pr("while",x)

-- dirty cached register overwritten by failing group Get
local function f7(t, n)
  local x = 1.25 + n * 0.5
  local y = t.miss
  local z = t.other or 0
  return x, y, z
end
local q={}
for i=1,3 do pr("f7", f7(q, i)) end
q.miss=4; q.other=5
for i=1,3 do pr("f7b", f7(q, i)) end
-- metamethod failure where cached x is needed
local mq=setmetatable({}, {__index=function(_,k) return 7 end})
for i=1,3 do pr("f7m", f7(mq, i)) end

-- table field stores of different value types in Set hot path
local function f8(t, i)
  local x = i * 2 + 1
  t.v = x
  local y = t.v + 1
  return y
end
local z={}
for i=1,5 do pr("f8", f8(z,i)) end
local function f9(t, v)
  t.v = v
  local y = (t.v or 0) + 1
  return y
end
for i=1,5 do pr("f9", pcall(f9, z, i), f9(z, "abc")) end
