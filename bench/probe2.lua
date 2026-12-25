local Zr,Zi,Tr2,Ti2 = 0.0,0.0,0.0,0.0
local it=0
while it<2 do
  local a = 2.0*Zr*Zi
  Zi = a + (-1)
  Zr = Tr2 - Ti2 + (-1.5)
  Tr2 = Zr*Zr
  Ti2 = Zi*Zi
  it = it+1
  print(it, Zr, Zi, Tr2, Ti2)
end
local x,y = -1.5,-1.0
print("t1", 2.0*x*y, x*y, 2.0*x*y + -1)
