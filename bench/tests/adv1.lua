-- 1. metatable changes / __index metamethod
local function f1(t)
  local s = 0
  for i=1,8 do
    local a, b = t.x, t.y
    s = s + a*2 + b*3
  end
  return s
end
local mk = function(x,y) return {x=x,y=y} end
local printres = {}
local t = mk(1,2)
print("f1 plain", f1(t))
setmetatable(t, {__index=function(_,k) return k=="x" and 10 or 20 end})
print("f1 meta1", f1(t))
setmetatable(t, nil)
print("f1 meta0", f1(t))
t.x = "bad"
print("f1 str", f1(t))
t.x = 5
print("f1 num", f1(t))

-- 2. missing keys and insertion/deletion
local function f2(t)
  local s = 0
  for i=1,6 do
    local a = t.a or 0
    local b = t.b or 0
    s = s + a*2 + b*3
  end
  return s
end
local u = {}
print("f2 empty", f2(u))
u.a=1; u.b=2
print("f2 added", f2(u))
u.a=nil
print("f2 deleted", f2(u))
for i=1,20 do u["k"..i]=i end
print("f2 resize", f2(u), u.a, u.b)
u.a=7
print("f2 readd", f2(u))

-- 3. NaN through table fields / dirty branch store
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
print("f3 nan", f3(n))
n.x=3; n.y=0/0
print("f3 nan2", f3(n))

-- 4. step negative / zero-ish loops
local function f4(a,b,c)
  local n=0; local s=0
  for i=a,b,c do n=n+1; s=s+i end
  return n,s
end
print("f4 neg", f4(10,1,-2))
print("f4 negf", f4(0,-5,-0.5))
print("f4 pos", f4(1,5,2))

-- 5. table with allnum then nonnum then numeric shape invalidation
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
print("f5 a", f5(w,false))
print("f5 b", f5(w,true))
print("f5 c", f5(w,false))
print("f5 val", w.z)

-- 6. while loop
local x=0; while x<3 do x=x+1 end; print("while",x)

-- 7. dirty cached register overwritten by failing group Get
local function f7(t, n)
  local x = 1.25 + n * 0.5
  local y = t.miss
  local z = t.other or 0
  return x + 0, y, z
end
local q={}
for i=1,3 do print("f7", f7(q, i)) end
q.miss=4; q.other=5
for i=1,3 do print("f7b", f7(q, i)) end
