local i=0; local Tr,Ti,limit=0.0,0.0,4.0; local c=0
while i<50 and Tr+Ti<=limit do c=c+1; Tr=Tr+1; i=i+1 end
print("cond", c, i, Tr, Ti)
local n=0
while n<3 and n>=0 do n=n+1 end
print("and2", n)
local a,b,c2 = 2.0*0/2-1.0, 2.0*1/2-1.5, 0.0
print("arith", a, b, c2)
local N=2
for y=0,N-1 do
  local Ci = 2.0*y/N - 1.0
  for x=0,N-1 do
    local Cr = 2.0*x/N - 1.5
    local Zr,Zi,Tr2,Ti2 = 0.0,0.0,0.0,0.0
    local it=0
    while it<50 and Tr2+Ti2 <= 4.0 do
      Zi = 2.0*Zr*Zi + Ci
      Zr = Tr2 - Ti2 + Cr
      Tr2 = Zr*Zr
      Ti2 = Zi*Zi
      it = it+1
    end
    print("pt", y, x, Cr, Ci, it, Tr2, Ti2, Tr2+Ti2 <= 4.0)
  end
end
