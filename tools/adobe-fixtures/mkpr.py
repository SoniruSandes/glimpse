import gzip, os
T=254016000000
def t(s): return int(s*T)
fr25=T//25
xml=['<?xml version="1.0" encoding="UTF-8" ?>','<PremiereData Version="3">','<Project ObjectRef="1"/>',
'<Project ObjectID="1" ClassID="62ad66dd" Version="43"><Node Version="1"><Properties><X>1</X></Properties></Node></Project>']
# media
def media(uid,path,rel=None,title=None):
    r=f'<Media ObjectUID="{uid}" ClassID="x" Version="30"><Node Version="1"><Properties Version="1"><A>1</A></Properties></Node>'
    r+=f'<ActualMediaFilePath>{path}</ActualMediaFilePath>'
    if rel: r+=f'<RelativePath>{rel}</RelativePath>'
    r+=f'<FilePath>{path}</FilePath><Title>{title or os.path.basename(path)}</Title></Media>'
    return r
os.makedirs('pr/proj/sub',exist_ok=True)
for f in ['pr/proj/media/a.mp4','pr/proj/sub/moved clip.mov','pr/proj/music.wav','pr/proj/media/still.png']:
    open(f,'wb').write(b'x')
abs_a=os.path.abspath('pr/proj/media/a.mp4')
xml.append(media('m-a',abs_a))
xml.append(media('m-b','C:\\\\Users\\\\ed\\\\Footage\\\\moved clip.mov'))     # stored elsewhere (windows) -> relink by name
xml.append(media('m-off','/Volumes/Gone/offline.mxf'))
xml.append(media('m-wav',os.path.abspath('pr/proj/music.wav')))
xml.append(media('m-png',os.path.abspath('pr/proj/media/still.png')))
xml.append(media('m-unused','/x/unused.mp4'))
n=100
def chain(kind,uid_base,media_uid,inp,name):
    # VideoClip/AudioClip + MediaSource + SubClip
    global n
    s=f'<{kind}MediaSource ObjectID="{n}"><MediaSource Version="4"><Media ObjectURef="{media_uid}"/></MediaSource></{kind}MediaSource>'
    s+=f'<{kind}Clip ObjectUID="clip-{n}"><Clip Version="18"><Source ObjectRef="{n}"/><InPoint>{inp}</InPoint><OutPoint>{inp+t(100)}</OutPoint></Clip></{kind}Clip>'
    s+=f'<SubClip ObjectUID="sub-{n}"><Name>{name}</Name><Clip ObjectRef="{n}"/></SubClip>'.replace(f'<Clip ObjectRef="{n}"/>',f'<Clip ObjectURef="clip-{n}"/>')
    n+=1
    return s,f'sub-{n-1}'
items=[]
def item(kind,idn,start,end,subuid,extra=''):
    return f'<{kind}ClipTrackItem ObjectID="{idn}"><ClipTrackItem Version="8"><ComponentOwner><Components ObjectRef="9999"/></ComponentOwner><SubClip ObjectURef="{subuid}"/><TrackItem Version="4"><Start>{start}</Start><End>{end}</End></TrackItem>{extra}</ClipTrackItem></{kind}ClipTrackItem>'
body=[]
c1,s1=chain('Video',0,'m-a',t(5),'A clip');body.append(c1)
c2,s2=chain('Video',0,'m-b',0,'Moved');body.append(c2)
c3,s3=chain('Video',0,'m-off',0,'Offline one');body.append(c3)
c4,s4=chain('Video',0,'m-png',0,'A still');body.append(c4)
c5,s5=chain('Video',0,'m-a',t(50),'Overlay');body.append(c5)
c6,s6=chain('Audio',0,'m-wav',0,'Music');body.append(c6)
c7,s7=chain('Video',0,'m-a',0,'Fast');body.append(c7)
# V1: a(0-4) @in5, moved(4-8), offline(8-10), gap 10-12, still(12-14), fast(14-16, speed 2)
body.append(item('Video',500,t(0),t(4),s1))
body.append(item('Video',501,t(4),t(8),s2))
body.append(item('Video',502,t(8),t(10),s3))
body.append(item('Video',503,t(12),t(14),s4))
body.append(item('Video',504,t(14),t(16),s7,'<PlaybackSpeed>2</PlaybackSpeed>'))
# V2: overlay covers 2-6 on top of V1
body.append(item('Video',505,t(2),t(6),s5))
body.append(item('Audio',506,t(0),t(16),s6))
trk=lambda kind,uid,idx,its:(f'<{kind}ClipTrack ObjectUID="{uid}" ClassID="y"><ClipTrack Version="3"><Track Version="4"><ID>1</ID><Index>{idx}</Index></Track><ClipItems Version="3"><TrackItems Version="1">'+''.join(f'<TrackItem Index="{i}" ObjectRef="{x}"/>' for i,x in enumerate(its))+f'</TrackItems></ClipItems></ClipTrack></{kind}ClipTrack>')
body.append(trk('Video','vt1',0,[500,501,502,503,504]))
body.append(trk('Video','vt2',1,[505]))
body.append(trk('Audio','at1',0,[506]))
body.append(f'<VideoTrackGroup ObjectID="200"><TrackGroup Version="1"><Tracks Version="1"><Track Index="1" ObjectURef="vt2"/><Track Index="0" ObjectURef="vt1"/></Tracks></TrackGroup><FrameRate>{fr25}</FrameRate><FrameRect>0,0,1920,1080</FrameRect></VideoTrackGroup>')
body.append('<AudioTrackGroup ObjectID="201"><TrackGroup Version="1"><Tracks Version="1"><Track Index="0" ObjectURef="at1"/></Tracks></TrackGroup></AudioTrackGroup>')
body.append('<Sequence ClassID="6a15d903" ObjectUID="seq-1" Version="11"><Node Version="1"><Properties><Name>ignored</Name></Properties></Node><TrackGroups Version="1"><TrackGroup Version="1" Index="0"><First ClassID="a" ObjectRef="200"/><Second ObjectRef="200"/></TrackGroup><TrackGroup Version="1" Index="1"><First ClassID="b" ObjectRef="201"/><Second ObjectRef="201"/></TrackGroup></TrackGroups><Name>Main Edit</Name></Sequence>')
xml+=body[:0]
xml+=[c for c in body]
xml.append('</PremiereData>')
data='\n'.join(xml).encode()
# media section inserted before? order irrelevant
open('pr/proj/test.prproj','wb').write(gzip.compress(data,mtime=0))
open('pr/proj/plain.prproj','wb').write(data)
print(len(data))
