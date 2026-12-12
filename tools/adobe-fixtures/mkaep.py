import struct
S=struct.pack
def ch(t,d):
    r=t+S('>I',len(d))+d
    return r+(b'\0' if len(d)&1 else b'')
def lst(ty,body): return ch(b'LIST',ty+body)
def idta(kind,id_): d=bytearray(24); d[0:2]=S('>H',kind); d[16:20]=S('>I',id_); return ch(b'idta',bytes(d))
def utf(s): return ch(b'Utf8',s.encode()+b'\0')
def cdta(dur,den,w,h,fps):
    d=bytearray(200); d[44:48]=S('>I',dur); d[48:52]=S('>I',den); d[140:142]=S('>H',w); d[142:144]=S('>H',h); d[156:158]=S('>H',fps); return ch(b'cdta',bytes(d))
def ldta(i,o,src,t=0,b1=0,b2=1):
    d=bytearray(140); d[12:16]=S('>i',0); d[16:20]=S('>I',24); d[20:24]=S('>i',i*24); d[24:28]=S('>I',24)
    d[28:32]=S('>i',o*24); d[32:36]=S('>I',24); d[37]=0; d[38]=b1; d[39]=b2; d[40:44]=S('>I',src); d[131]=t; return ch(b'ldta',bytes(d))
def layer(name,i,o,src,**k): return lst(b'Layr',ldta(i,o,src,**k)+utf(name)+lst(b'tdgp',ch(b'junk',b'1234')))
foot=lst(b'Item',idta(7,5)+utf('clip.mp4')+ch(b'alas',b'{"fullpath":"C:\\\\Gone\\\\clip.mp4"}'))
pre=lst(b'Item',idta(4,6)+utf('Pre-comp')+cdta(48,24,640,360,24))
comp=lst(b'Item',idta(4,7)+utf('Main')+cdta(240,24,1920,1080,24)+layer('Video',0,5,5,b2=0b101)+layer('-_0_/-',1,9,6)+layer('Title',2,4,0,t=3)+layer('Bad',9,1,0)+layer('Glow',0,10,0,b1=2))
body=b'Egg!'+ch(b'head',S('>II',0,0))+lst(b'Fold',foot+pre+comp)
xmp=b'<?xpacket begin=""?><x xmp:CreatorTool="Adobe After Effects 24.0"/><?xpacket end="w"?>'
data=b'RIFX'+S('>I',len(body))+body+xmp
open('aep1.aep','wb').write(data)
