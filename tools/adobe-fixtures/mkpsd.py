import struct, zlib, io, sys
from PIL import Image
S=struct.pack
def packbits(row):
    out=bytearray(); i=0; n=len(row)
    while i<n:
        j=i
        while j+1<n and row[j+1]==row[i] and j-i<127: j+=1
        if j>i:
            out+=bytes([(257-(j-i+1))&0xff, row[i]]); i=j+1
        else:
            k=i
            while k<n and (k+1>=n or row[k+1]!=row[k]) and k-i<127: k+=1
            if k==i:k=i+1
            out+=bytes([k-i-1])+bytes(row[i:k]); i=k
    return bytes(out)
def pascal(s,pad):
    b=s.encode('latin1'); r=bytes([len(b)])+b
    while len(r)%pad: r+=b'\0'
    return r
def uni(s):
    u=s.encode('utf-16-be'); return S('>I',len(s))+u
def block(key,data,big=False,sig=b'8BIM',pad=1,longkeys=()):
    L=len(data)
    if big and key in longkeys: hdr=sig+key+S('>Q',L)
    else: hdr=sig+key+S('>I',L)
    d=data
    while len(d)%pad: d+=b'\0'
    return hdr+d
LONG=(b'LMsk',b'Lr16',b'Lr32',b'Layr',b'lnk2')
def layer_record(name,vis=True,op=255,blend=b'norm',blocks=b'',big=False,rect=(0,0,4,4)):
    ex=S('>I',0)+S('>I',0)+pascal(name,4)+blocks   # no mask, no ranges
    rec=S('>iiii',*rect)+S('>H',1)+(S('>hQ',0,0) if big else S('>hI',0,0))
    rec+=b'8BIM'+blend+bytes([op,0,0 if vis else 2,0])+S('>I',len(ex))+ex
    return rec
def lsct(t): return block(b'lsct',S('>I',t),pad=1)
def txt(s):
    u=s.replace('\n','\r')
    d=b'\0'*50+b'\0\0\0\x10'+b'\0\0\0\x00Txt TEXT'.replace(b'\0\0\0\x00Txt',b'\0\0\0\0Txt')+uni(u)
    d+=b'/FontSet [ << /Name (ArialMT) /Script 0 >> ]'
    return d
def build(path,w=8,h=6,depth=8,mode=3,comp=0,big=False,layers16=False,layers=True,thumb=True,palette=False,alpha=False):
    ch={3:3,4:4,1:1,9:3,2:1,0:1}[mode]+(1 if alpha else 0)
    hdr=b'8BPS'+S('>H',2 if big else 1)+b'\0'*6+S('>HIIHH',ch,h,w,depth,mode)
    cm=S('>I',768)+bytes(range(256))+bytes(255-i for i in range(256)) +bytes((i*3)%256 for i in range(256)) if palette else S('>I',0)
    # resources
    res=b''
    def r(id,data,name=b''):
        nm=bytes([len(name)])+name
        if len(nm)%2: nm+=b'\0'
        d=data+(b'\0' if len(data)%2 else b'')
        return b'8BIM'+S('>H',id)+nm+S('>I',len(data))+d
    res+=r(1005,S('>IHHIHH',300*65536,1,1,300*65536,1,1))
    if thumb:
        im=Image.new('RGB',(16,12),(200,30,30)); b=io.BytesIO(); im.save(b,'JPEG'); j=b.getvalue()
        res+=r(1036,S('>IIIIIIHH',1,16,12,32,len(j),len(j),24,1)+j)
    res+=r(1060,b'<?xpacket begin=""?><x:xmpmeta><rdf:RDF><rdf:Description xmp:CreatorTool="Adobe Photoshop 25.0" photoshop:ColorMode="3"/></rdf:RDF></x:xmpmeta><?xpacket end="w"?>')
    # layers
    lm=b''
    if layers:
        recs=[]
        recs.append(layer_record('</Layer group>'.replace('</Layer group>','</Layer group>'),vis=False,blocks=lsct(3),big=big))
        recs.append(layer_record('Inside',blocks=block(b'luni',uni('Inside é')),big=big))
        recs.append(layer_record('Title',blend=b'mul ',op=128,blocks=block(b'luni',uni('Headline'))+block(b'TySh',txt('Hello\nWorld')),big=big))
        recs.append(layer_record('Group 1',blocks=lsct(1)+block(b'luni',uni('My Group')),big=big))
        recs.append(layer_record('Curves 1',blocks=block(b'curv',b'\0'*8),big=big))
        recs.append(layer_record('Hidden bg',vis=False,big=big,blocks=block(b'SoLd',b'\0'*4)))
        cnt=-len(recs) if alpha else len(recs)
        body=S('>h',cnt)+b''.join(recs)
        # channel data placeholder: nothing (we never read it)
        body+=b'\0'*8
        if len(body)%2: body+=b'\0'
        if layers16:
            li=(S('>Q',0) if big else S('>I',0))
            glob=S('>I',0)+block(b'Lr16',body,big=big,sig=b'8BIM',pad=4,longkeys=LONG)
        else:
            li=(S('>Q',len(body)) if big else S('>I',len(body)))+body
            glob=S('>I',0)
        # linked file
        name='photo.png'
        entry=b'liFE'+S('>I',7)+bytes([4])+b'abcd'+uni(name)+b'PNG '+b'8BIM'+S('>Q',12345)
        entry+=b'\0'*(0)
        lnk=S('>Q',len(entry))+entry
        while len(lnk)%4: lnk+=b'\0'
        glob+=block(b'lnk2',lnk,big=big,pad=4,longkeys=LONG)
        lm=li+glob
    lmsec=(S('>Q',len(lm)) if big else S('>I',len(lm)))+lm
    # image data: gradient planes
    planes=[]
    bps=max(depth//8,1)
    def val(c,x,y):
        base=[(x*255//(w-1)),(y*255//(h-1)),((x+y)*255//(w+h-2)),(255)][c%4]
        if mode==4: base=[40,90,200,255][c]   # inverted CMYK: c=40,m=90,y=200,k=255 (no black)
        if mode==1: base=(x*255//(w-1))
        if mode==2: base=(x%4)
        if mode==9: base=[200,128+10,128-20][c]
        return base
    for c in range(ch):
        rows=[]
        for y in range(h):
            row=bytearray()
            for x in range(w):
                v=val(c,x,y)
                if depth==8: row.append(v)
                elif depth==16: row+=S('>H',v*257)
                elif depth==1: pass
            if depth==1:
                row=bytearray(((1 if (x%2==0) else 0) << (7-(x%8))) if False else 0 for x in range((w+7)//8))
                for x in range(w):
                    if (x+y)%2==0: row[x//8]|=1<<(7-(x%8))
            rows.append(bytes(row))
        planes.append(rows)
    if comp==0:
        img=S('>H',0)+b''.join(b''.join(p) for p in planes)
    elif comp==1:
        counts=b'';data=b''
        for p in planes:
            for row in p:
                pb=packbits(row); counts+=S('>I' if big else '>H',len(pb)); data+=pb
        img=S('>H',1)+counts+data
    else:
        raw=bytearray()
        for p in planes:
            for row in p:
                if comp==3:
                    if depth==8:
                        d=bytearray(row)
                        for i in range(len(d)-1,0,-1): d[i]=(d[i]-d[i-1])&255
                        raw+=d
                    else:
                        words=[struct.unpack('>H',row[i:i+2])[0] for i in range(0,len(row),2)]
                        out=[words[0]]+[(words[i]-words[i-1])&0xffff for i in range(1,len(words))]
                        raw+=b''.join(S('>H',v) for v in out)
                else: raw+=row
        img=S('>H',comp)+b'\x78\x9c'[:0]+zlib.compress(bytes(raw))
    open(path,'wb').write(hdr+cm+S('>I',len(res))+res+lmsec+img)
build('psd/rgb8_rle.psd',comp=1)
build('psd/rgb8_raw_alpha.psd',comp=0,alpha=True)
build('psd/rgb16_lr16.psd',depth=16,comp=0,layers16=True)
build('psd/cmyk8.psd',mode=4,comp=1)
build('psd/rgb8_zippred.psd',comp=3)
build('psd/rgb16_zippred.psd',depth=16,comp=3)
build('psd/rgb8_zip.psd',comp=2)
build('psd/big_rle.psb',big=True,comp=1,layers16=True)
build('psd/big_raw.psb',big=True,comp=0)
build('psd/gray8.psd',mode=1,comp=1)
build('psd/lab8.psd',mode=9,comp=0)
build('psd/indexed.psd',mode=2,comp=0,palette=True)
build('psd/bitmap.psd',mode=0,depth=1,comp=0)
build('psd/nolayers.psd',comp=1,layers=False)
print('ok')
