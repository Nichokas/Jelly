"""Build the varied media library that scripts/fuzz_diff.py serves from both servers.

The files cover the cases where servers tend to disagree: several versions and tracks, numbering
gaps, double episodes, specials, articles and accents in names, missing metadata, broken and odd NFO
files, local artwork, extras, stacks, ignored folders, multi-disc and tagless music, books and photos. Everything is generated with FFmpeg.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import time
import zipfile
from pathlib import Path

EPOCH = 1_700_000_000


def ffmpeg(*args: object) -> None:
    subprocess.run(['ffmpeg', '-nostdin', '-loglevel', 'error', '-y', *map(str, args)], check=True)


class Builder:
    def __init__(self, media: Path, parts: Path):
        self.media = media
        self.parts = parts
        parts.mkdir(parents=True, exist_ok=True)

    def text(self, relative: str, body: str) -> None:
        path = self.media / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(body)

    def copy(self, source: Path, *relatives: str) -> None:
        for relative in relatives:
            path = self.media / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, path)
            time.sleep(0.02)  # Distinct creation times give date orders one right answer.

    def clip(self, name: str, *extra: object, size: str = '160x90', seconds: int = 4,
             video: tuple = ('-c:v', 'libx264', '-pix_fmt', 'yuv420p'), rate: int = 12) -> Path:
        path = self.parts / name
        ffmpeg('-f', 'lavfi', '-i', f'testsrc2=size={size}:rate={rate}', '-f', 'lavfi', '-i',
               'sine=frequency=330', '-t', seconds, '-map', '0:v', '-map', '1:a', *video,
               '-c:a', 'aac', '-metadata:s:a:0', 'language=eng', *extra, path)
        return path

    def image(self, name: str, color: str, size: str) -> Path:
        path = self.parts / name
        ffmpeg('-f', 'lavfi', '-i', f'color={color}:s={size}', '-frames:v', 1, path)
        return path

    def song(self, relative: str, frequency: int, tags: dict[str, object], codec: str = 'flac',
             cover: Path | None = None, seconds: int = 3) -> None:
        path = self.media / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        art = ('-i', cover, '-map', '0:a', '-map', '1:v', '-c:v', 'copy', '-disposition:v', 'attached_pic') if cover else ()
        labels = [part for key, value in tags.items() for part in ('-metadata', f'{key}={value}')]
        ffmpeg('-f', 'lavfi', '-i', f'sine=frequency={frequency}', *art, '-t', seconds, '-c:a', codec, *labels, path)
        time.sleep(0.02)


def srt(text: str) -> str:
    return f'1\n00:00:01,000 --> 00:00:02,000\n{text}\n\n2\n00:00:02,500 --> 00:00:03,500\n<i>{text}</i> again\n'


def movies(b: Builder) -> None:
    base = b.clip('base.mp4')
    poster = b.image('poster.png', 'blue', '64x96')
    wide = b.image('wide.jpg', 'green', '320x180')
    logo = b.image('logo.png', 'red', '120x40')

    b.copy(base, 'movies/Alpha River (2024)/Alpha River (2024).mp4')
    b.text('movies/Alpha River (2024)/Alpha River (2024).nfo', '''<movie>
<title>Alpha River</title><originaltitle>Alpha Original</originaltitle><sorttitle>River Alpha</sorttitle>
<year>2024</year><premiered>2024-02-02</premiered><plot>Alpha plot with &amp; and "quotes".</plot>
<outline>Short outline</outline><tagline>One river.</tagline><rating>7.2</rating><criticrating>81</criticrating>
<mpaa>PG</mpaa><customrating>PG-13</customrating><genre>Drama</genre><genre>Mystery</genre>
<studio>Example Studios</studio><studio>Second Studio</studio><tag>Rain</tag><tag>water</tag>
<country>Spain</country><country>France</country><language>es</language>
<actor><name>Alex Doe</name><role>Sam</role><order>0</order></actor>
<actor><name>Bea Roe</name><role>Lee</role><order>1</order><type>GuestStar</type></actor>
<director>Jo Doe</director><credits>Wren Poe</credits><trailer>https://www.youtube.com/watch?v=abcdefghijk</trailer>
<uniqueid type="imdb" default="true">tt1234567</uniqueid><uniqueid type="tmdb">4242</uniqueid>
<set><name>River Set</name></set><dateadded>2024-03-04 05:06:07</dateadded><lockdata>true</lockdata>
</movie>''')
    b.text('movies/Alpha River (2024)/Alpha River (2024).eng.srt', srt('Hello'))
    b.text('movies/Alpha River (2024)/Alpha River (2024).es.forced.srt', srt('Hola'))
    b.text('movies/Alpha River (2024)/Alpha River (2024).en.sdh.srt', srt('[noise]'))
    b.copy(poster, 'movies/Alpha River (2024)/poster.png')
    b.copy(wide, 'movies/Alpha River (2024)/fanart.jpg', 'movies/Alpha River (2024)/fanart1.jpg',
           'movies/Alpha River (2024)/landscape.jpg', 'movies/Alpha River (2024)/banner.jpg')
    b.copy(logo, 'movies/Alpha River (2024)/logo.png', 'movies/Alpha River (2024)/clearart.png',
           'movies/Alpha River (2024)/disc.png')

    b.copy(base, 'movies/Beta Crossing (2020).mp4')
    b.text('movies/Beta Crossing (2020).nfo',
           '<movie><title>Beta Crossing</title><year>2020</year><premiered>2020-05-05</premiered>'
           '<genre>Comedy</genre><studio>Example Studios</studio><tag>Sun</tag><rating>5.1</rating><mpaa>G</mpaa></movie>')
    b.copy(base, 'movies/Gamma Lake.mp4')

    # Several tracks, chapters, a font attachment-free ASS subtitle and default flags.
    (b.parts / 'a.srt').write_text(srt('Embedded'))
    (b.parts / 'meta.txt').write_text(
        ';FFMETADATA1\ntitle=Embedded Title\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=2000\ntitle=Opening\n'
        '[CHAPTER]\nTIMEBASE=1/1000\nSTART=2000\nEND=6000\n')
    tracks = b.parts / 'tracks.mkv'
    ffmpeg('-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=24', '-f', 'lavfi', '-i', 'sine=frequency=330',
           '-f', 'lavfi', '-i', 'anullsrc=channel_layout=5.1:sample_rate=48000', '-i', b.parts / 'a.srt',
           '-i', b.parts / 'meta.txt', '-t', 6, '-map', '0:v', '-map', '1:a', '-map', '2:a', '-map', '1:a',
           '-map', '3:s', '-map', '3:s', '-map_metadata', '4', '-map_chapters', '4', '-c:v', 'libx264',
           '-pix_fmt', 'yuv420p', '-c:a:0', 'aac', '-c:a:1', 'ac3', '-c:a:2', 'flac', '-c:s:0', 'srt', '-c:s:1', 'ass',
           '-metadata:s:a:0', 'language=eng', '-metadata:s:a:1', 'language=spa', '-metadata:s:a:1', 'title=Castellano 5.1',
           '-metadata:s:a:2', 'language=eng', '-metadata:s:a:2', 'title=Commentary',
           '-metadata:s:s:0', 'language=eng', '-metadata:s:s:1', 'language=spa', '-metadata:s:s:1', 'title=Forzados',
           '-disposition:a:0', '0', '-disposition:a:1', 'default', '-disposition:a:2', 'comment',
           '-disposition:s:0', '0', '-disposition:s:1', 'forced', tracks)
    b.copy(tracks, 'movies/The Delta Tracks (2021)/The Delta Tracks (2021).mkv')
    b.text('movies/The Delta Tracks (2021)/movie.nfo',
           '<movie><title>The Delta Tracks</title><year>2021</year><premiered>2021-12-31</premiered><mpaa>R</mpaa>'
           '<genre>Drama</genre><genre>Science Fiction</genre><rating>8.8</rating><tmdbid>99</tmdbid>'
           '<actor><name>Alex Doe</name><role>Narrator</role></actor></movie>')

    # Two versions of one title, in different codecs and sizes.
    hevc = b.clip('hevc.mkv', size='1920x1080', seconds=2, rate=24,
                  video=('-c:v', 'libx265', '-pix_fmt', 'yuv420p10le', '-x265-params', 'log-level=error',
                         '-color_primaries', 'bt2020', '-color_trc', 'smpte2084', '-colorspace', 'bt2020nc'))
    b.copy(hevc, 'movies/Versions (2019)/Versions (2019) - 1080p HDR.mkv')
    b.copy(base, 'movies/Versions (2019)/Versions (2019) - 90p.mp4')

    for name in ('Feature.mp4', 'Feature-trailer.mp4', 'trailers/Promo.mp4', 'extras/Clip.mp4',
                 'behind the scenes/Behind.mp4', 'deleted scenes/Cut.mp4', 'interviews/Talk.mp4',
                 'featurettes/Outtake.mp4', 'backdrops/Loop.mp4'):
        b.copy(base, f'movies/Feature (2023)/{name}')
    b.text('movies/Feature (2023)/Feature.nfo',
           '<movie><title>Feature</title><year>2023</year><premiered>2023-03-03</premiered><genre>Drama</genre>'
           '<studio>Feature Studios</studio><tag>Rain</tag><rating>8.1</rating><mpaa>PG-13</mpaa></movie>')
    b.song('movies/Feature (2023)/theme.mp3', 500, {'title': 'Theme'}, codec='libmp3lame')

    b.copy(base, 'movies/Stacked (2018)/Stacked (2018)-cd1.mp4', 'movies/Stacked (2018)/Stacked (2018)-cd2.mp4')
    b.copy(base, 'movies/Ámbar niño (2017)/Ámbar niño (2017).mp4', 'movies/10,000 & more; (2016) [tmdbid=555]/10,000 & more; (2016).mp4',
           'movies/A Quiet Same (2001)/A Quiet Same (2001).mp4', 'movies/Quiet Same (2011)/Quiet Same (2011).mp4',
           'movies/日本の川 (2015)/日本の川 (2015).mp4', 'movies/An Unrated (1999)/An Unrated (1999).mp4')
    b.text('movies/An Unrated (1999)/An Unrated (1999).nfo', '<movie><title>An Unrated</title><year>1999</year></movie>')
    b.copy(b.clip('old.avi', video=('-c:v', 'mpeg4', '-vtag', 'xvid')), 'movies/Old Codec (1985).avi')
    b.copy(b.clip('vp9.webm', '-c:a', 'libopus', video=('-c:v', 'libvpx-vp9', '-b:v', '100k')), 'movies/Web Clip (2022).webm')


def shows(b: Builder) -> None:
    base, poster, wide = b.parts / 'base.mp4', b.parts / 'poster.png', b.parts / 'wide.jpg'

    def episode(relative: str, title: str, season: int, number: int, extra: str = '') -> None:
        b.copy(base, relative + '.mp4')
        b.text(relative + '.nfo', f'<episodedetails><title>{title}</title><season>{season}</season>'
                                  f'<episode>{number}</episode>{extra}</episodedetails>')

    root = 'tv/The Pilots (2026)'
    episode(f'{root}/Season 01/The Pilots - S01E01 - Pilot', 'Pilot', 1, 1,
            '<aired>2026-01-05</aired><plot>First plot</plot><rating>7.5</rating><director>Jo Doe</director>'
            '<credits>Wren Poe</credits><actor><name>Guest One</name><role>Pilot</role><type>GuestStar</type></actor>'
            '<uniqueid type="tvdb">777</uniqueid><runtime>42</runtime>')
    episode(f'{root}/Season 01/The Pilots - S01E02 - Second Pilot', 'Second Pilot', 1, 2, '<aired>2026-01-12</aired>')
    episode(f'{root}/Season 01/The Pilots - S01E04 - After the gap', 'After the gap', 1, 4, '<aired>2026-01-26</aired>')
    episode(f'{root}/Season 02/The Pilots - S02E01-E02 - Double', 'Double', 2, 1, '<aired>2026-09-01</aired>')
    b.copy(base, f'{root}/Season 02/The Pilots - S02E03.mp4')
    episode(f'{root}/Specials/The Pilots - S00E01 - Behind the scenes', 'Behind the scenes', 0, 1,
            '<airsbefore_season>1</airsbefore_season><airsbefore_episode>2</airsbefore_episode><aired>2026-01-08</aired>')
    b.text(f'{root}/tvshow.nfo',
           '<tvshow><title>The Pilots</title><year>2026</year><premiered>2026-01-05</premiered><plot>Show plot</plot>'
           '<genre>Drama</genre><genre>Adventure</genre><studio>Pilot Studios</studio><mpaa>TV-14</mpaa><rating>8.4</rating>'
           '<status>Continuing</status><tag>Sky</tag><actor><name>Alex Doe</name><role>Captain</role></actor>'
           '<uniqueid type="tvdb">123456</uniqueid><uniqueid type="imdb">tt7654321</uniqueid></tvshow>')
    b.copy(poster, f'{root}/poster.png', f'{root}/season01-poster.png')
    b.copy(wide, f'{root}/fanart.jpg', f'{root}/Season 01/The Pilots - S01E01 - Pilot-thumb.jpg')
    b.text(f'{root}/Season 01/The Pilots - S01E01 - Pilot.en.srt', srt('Takeoff'))

    ended = 'tv/Ended Show (2005)'
    b.text(f'{ended}/tvshow.nfo', '<tvshow><title>Ended Show</title><year>2005</year><premiered>2005-04-04</premiered>'
                                  '<enddate>2007-06-07</enddate><status>Ended</status><genre>Comedy</genre><mpaa>TV-G</mpaa></tvshow>')
    for season in (1, 2):
        for number in (1, 2, 3):
            b.copy(base, f'{ended}/Season {season}/Ended Show S{season:02}E{number:02}.mp4')
    b.copy(base, 'tv/No Metadata/No Metadata 1x01.mp4', 'tv/No Metadata/No Metadata 1x02.mp4',
           'tv/Daily News/Season 2024/Daily News 2024-05-06.mp4',
           'tv/Élite Ñandú/Season 1/Élite Ñandú S01E01.mp4')


def music(b: Builder) -> None:
    poster = b.parts / 'poster.png'
    common = {'artist': 'Example Artist', 'album_artist': 'Example Artist', 'album': 'Example Album',
              'genre': 'Soundtrack', 'date': 2022, 'disc': 1}
    album = 'music/Example Artist/Example Album'
    for index, title in enumerate(('First Song', 'Second Song', 'Finale'), 1):
        b.song(f'{album}/{index:02} - {title}.flac', 330 + 110 * index, dict(common, title=title, track=f'{index}/3'))
    b.text(f'{album}/01 - First Song.lrc', '[ti:First Song]\n[00:00.50]First line\n[00:01.75]Second line\n')
    b.copy(poster, f'{album}/cover.png')
    for disc in (1, 2):
        for index in (1, 2):
            b.song(f'music/Example Artist/Two Discs/CD{disc}/{index:02} Part {disc}{index}.mp3', 200 + 50 * disc + index,
                   {'title': f'Part {disc}{index}', 'artist': 'Example Artist; Guest Singer', 'album_artist': 'Example Artist',
                    'album': 'Two Discs', 'track': index, 'disc': f'{disc}/2', 'genre': 'Rock; Jazz', 'date': '1998-07-06'},
                   codec='libmp3lame', cover=poster)
    b.song('music/Various Artists/Mixtape/01 Opener.m4a', 700,
           {'title': 'Opener', 'artist': 'Guest Singer', 'album_artist': 'Various Artists', 'album': 'Mixtape', 'track': 1}, codec='aac')
    b.song('music/Various Artists/Mixtape/02 Closer.m4a', 720,
           {'title': 'Closer', 'artist': 'Ñu Band', 'album_artist': 'Various Artists', 'album': 'Mixtape', 'track': 2}, codec='aac')
    b.song('music/Loose/untagged.mp3', 800, {}, codec='libmp3lame')
    b.song('music/The Night Owls/A Late Show/01 Sung.flac', 840,
           {'title': 'Sung', 'artist': 'The Night Owls', 'album_artist': 'The Night Owls', 'album': 'A Late Show',
            'track': 1, 'date': '2011-03-04', 'LYRICS': '[00:01.00]Inside the tag'})
    b.song('music/The Night Owls/A Late Show/02 Spoken.mp3', 860,
           {'title': 'Spoken', 'artist': 'The Night Owls', 'album_artist': 'The Night Owls', 'album': 'A Late Show',
            'track': 2, 'date': 2011, 'lyrics-eng': 'Plain words\nin two lines'}, codec='libmp3lame')


def files(b: Builder) -> None:
    for name, color, size in (('Beach', 'cyan', '96x64'), ('Dunes', 'orange', '64x96')):
        b.copy(b.image(f'{name}.jpg', color, size), f'Photos/Trip/{name}.jpg')
    b.copy(b.parts / 'base.mp4', 'Photos/Trip/Waves.mp4', 'Photos/Birthday.mp4')
    book = b.media / 'Books/Jane Writer/Reading.epub'
    book.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(book, 'w') as bundle:
        bundle.writestr('mimetype', 'application/epub+zip')
        bundle.writestr('META-INF/container.xml',
                        '<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles>'
                        '<rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>')
        bundle.writestr('book.opf', '<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id"><metadata '
                                    'xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="id">reading</dc:identifier>'
                                    '<dc:title>Reading</dc:title><dc:language>en</dc:language></metadata><manifest/><spine/></package>')


def rare_movies(b: Builder) -> None:
    """Names, stacks, versions and NFO files that a tidy library does not have."""
    base, poster = b.parts / 'base.mp4', b.parts / 'poster.png'
    for name in ('Two Cuts (2012)/Two Cuts (2012) - Directors Cut.mp4', 'Two Cuts (2012)/Two Cuts (2012).mp4',
                 'Many Sizes (2013)/Many Sizes (2013) - 720p.mp4', 'Many Sizes (2013)/Many Sizes (2013) - 1080p.mp4',
                 'Many Sizes (2013)/Many Sizes (2013) [Remux].mp4', 'Mixed Pair (2010)/One Film (2010).mp4',
                 'Mixed Pair (2010)/Other Film (2011).mp4', 'Disc Stack (2009)/Disc Stack (2009) disc 1.mp4',
                 'Disc Stack (2009)/Disc Stack (2009) disc 2.mp4', 'Letter Stack part a.mp4', 'Letter Stack part b.mp4',
                 'Dots.And.Under_scores.2014.1080p.BluRay.x264-GRP.mp4', 'Cube [imdbid-tt7654321] (2013)/Cube (2013) 3D HSBS.mp4',
                 'Braces {tmdb-777} (2008).mp4', 'Upper Ext (2003).MP4', 'Mixed Ext (2004).Mp4',
                 'With Subs Dir (2002)/With Subs Dir (2002).mp4', 'With Other Dir (2002)/With Other Dir (2002) DVDRip.mp4',
                 'Genre Shelf/Shelf One (1991).mp4', 'Genre Shelf/Deep/Shelf Two (1992)/Shelf Two (1992).mp4',
                 'Ignored Dir/Ignored (1990).mp4', '2001 A Voyage (1968)/2001 A Voyage (1968).mp4', '1917 (2019).mp4',
                 '[Group] Tagged Film - 07 [1080p][ABCD1234].mp4', 'Sample Size (2005)/Sample Size (2005).mp4',
                 'Theme Film (2006)/Theme Film (2006).mp4', 'Theme Film (2006)/Theme Film (2006)-behindthescenes.mp4',
                 'Theme Film (2006)/Theme Film (2006)-other.mp4', 'Theme Film (2006)/trailer2.mp4',
                 'Theme Film (2006)/backdrops/Loop.mp4', 'Theme Film (2006)/extra/Bonus.mp4'):
        b.copy(base, f'movies/{name}')
    b.text('movies/With Subs Dir (2002)/Subs/English.srt', srt('Subs'))
    b.text('movies/With Other Dir (2002)/Notes/readme.txt', 'notes')
    b.text('movies/Ignored Dir/.ignore', '')
    b.song('movies/Theme Film (2006)/theme-music/Tune.mp3', 520, {'title': 'Tune Title'}, codec='libmp3lame')
    for number, (name, nfo) in enumerate((
            ('Cut', '<movie><title>Cut Title</title><year>1971</year>'),
            ('Ampersand', '<movie><title>Kept Title</title><plot>Salt & pepper</plot><year>1972</year></movie>'),
            ('Foreign Root', '<tvshow><title>Foreign Title</title></tvshow>'),
            ('Link Only', 'https://www.imdb.com/title/tt0111161/\n'),
            ('Doctype', '<!DOCTYPE movie [<!ENTITY t "x">]><movie><title>&t;</title></movie>'),
            ('Mixed Text', '<movie><title>Before</title><plot>Some <b>bold</b> text</plot><year>1973</year></movie>'),
            ('Trailing Link', '<movie><title>Trailing</title></movie>\nhttps://www.themoviedb.org/movie/278-x'),
            ('Repeated', '<movie><title>One</title><title>Two</title><genre>A / B</genre><genre>a</genre><country>X / Y</country>'
                         '<country>Z</country><tagline>First</tagline><tagline>Last</tagline><year>1800</year>'
                         '<premiered>1974-03-02</premiered><releasedate>1975-01-01</releasedate><credits>Ann / Bo</credits>'
                         '<director>Cy, Di</director><writer>Ed; Flo</writer><style>Noir</style><tag> noir </tag></movie>'),
            ('Odd Ratings', '<movie><title>Odd Ratings</title><rating>7,25</rating><ratings><rating name="imdb" max="10" default="true">'
                            '<value>6.5</value></rating><rating name="tomatometerallcritics" max="100"><value>88</value></rating></ratings>'
                            '<year> 1976 </year><premiered>1976-13-40</premiered><runtime>95 min</runtime><criticrating>x</criticrating></movie>'),
            ('Odd People', '<movie><title>Odd People</title><actor><name>Ann Lee</name></actor><actor><name>ann lee</name><role>Queen</role>'
                           '<order>5</order></actor><actor><name>Zed</name><type>Producer</type><order>1</order></actor><actor><role>Nobody</role></actor>'
                           '<actor><name>Bo</name><type>Unheard</type></actor><producer>Skipped</producer></movie>'),
            ('Odd Ids', '<movie><title>Odd Ids</title><id>tt0068646</id><uniqueid type="Tmdb">abc</uniqueid><uniqueid type="custom">c-1</uniqueid>'
                        '<uniqueid type="imdb">nm1</uniqueid><tmdbid>0</tmdbid><tvdbid>55</tvdbid><tmdbcolid>12</tmdbcolid></movie>'),
            ('Empty Values', '<movie><title></title><plot> </plot><genre/><year/><rating>0</rating><tagline/><originaltitle/></movie>'),
            ('Entities', '<movie><title>Caf&#233; &lt;Noir&gt;</title><plot><![CDATA[Raw <b>&</b>]]></plot><trailer>'
                         'plugin://plugin.video.youtube/play/?video_id=abcdefghijk</trailer><lockedfields>Name|Genres</lockedfields></movie>'),
    )):
        b.copy(base, f'movies/{name} NFO (19{80 + number})/{name} NFO (19{80 + number}).mp4')
        b.text(f'movies/{name} NFO (19{80 + number})/{name} NFO (19{80 + number}).nfo', nfo)
    b.copy(base, 'movies/Both NFO (1995)/Both NFO (1995).mp4')
    b.text('movies/Both NFO (1995)/movie.nfo', '<movie><title>From movie.nfo</title></movie>')
    b.text('movies/Both NFO (1995)/Both NFO (1995).nfo', '<movie><title>From the file name</title></movie>')
    for folder, names in (('Folder Art (1996)', ('folder.jpg', 'background.jpg', 'clearlogo.png', 'cdart.png', 'thumb.jpg')),
                          ('Prefix Art (1997)', ('Prefix Art (1997)-poster.jpg', 'Prefix Art (1997)-fanart.jpg', 'Prefix Art (1997)-banner.jpg')),
                          ('Backdrop Art (1998)', ('cover.png', 'backdrop.jpg', 'backdrop1.jpg', 'backdrop2.jpg', 'fanart-1.jpg', 'extrafanart/a.jpg'))):
        b.copy(base, f'movies/{folder}/{folder}.mp4')
        b.copy(poster, *(f'movies/{folder}/{name}' for name in names))


def rare_shows(b: Builder) -> None:
    base, poster = b.parts / 'base.mp4', b.parts / 'poster.png'
    for name in ('Absolute Anime/[Group] Absolute Anime - 05 [1080p].mp4', 'Absolute Anime/[Group] Absolute Anime - 12 [1080p].mp4',
                 'Dates Show/Dates Show - 2019.03.04 - Guest.mp4', 'Dates Show/Dates Show 05-06-2018.mp4',
                 'Multi Forms/Season 1/Multi Forms S01E01E02.mp4', 'Multi Forms/Season 1/Multi Forms S01E03-E04.mp4',
                 'Multi Forms/Season 1/Multi Forms 1x05-06.mp4', 'Multi Forms/Season 1/Multi Forms S01E07-08.mp4',
                 'Multi Forms/Season 1/Multi Forms S01E09-720p.mp4', 'Multi Forms/Season 1/Multi Forms Episode 10.mp4',
                 'Nested/Season 1/Disc 1/Nested S01E01.mp4', 'Nested/Season 1/Disc 2/Nested S01E02.mp4',
                 'Seasons/Season 1 - The Start/Seasons S01E01.mp4', 'Seasons/S02/Seasons S02E01.mp4', 'Seasons/3/01.mp4',
                 'Seasons/Temporada 4/Seasons 4x01.mp4', 'Seasons/Season 5 [1080p]/Seasons S05E01.mp4', 'Seasons/Extras/Bonus.mp4',
                 'Folder Episodes/Season 1/Folder Episodes S01E01/clip.mp4', 'Flat/Flat S01E01.mp4', 'Flat/Flat S02E01.mp4',
                 'Versioned/Season 1/Versioned S01E01 - 720p.mp4', 'Versioned/Season 1/Versioned S01E01 - 1080p.mp4',
                 'Versioned/Season 1/Versioned S01E02.mp4', 'Id Show [tvdbid-4321] (2011)/Season 1/Id Show S01E01 [tvdbid=99].mp4',
                 'Dotted.Show.2012/Dotted.Show.S01E01.720p.WEB-DL.mp4', 'Blocks/Season 1/Blocks S01E01-E02.mp4',
                 'Renumbered/Season 1/Renumbered S01E01.mp4'):
        b.copy(base, f'tv/{name}')
    b.text('tv/Blocks/Season 1/Blocks S01E01-E02.nfo',
           '<episodedetails><title>Second</title><episode>2</episode><season>1</season><plot>Two</plot></episodedetails>\n'
           '<episodedetails><title>First</title><episode>1</episode><season>1</season><plot>One</plot></episodedetails>')
    b.text('tv/Renumbered/Season 1/Renumbered S01E01.nfo',
           '<episodedetails><title>Moved</title><season>1</season><episode>7</episode><aired>2011-01-02</aired></episodedetails>')
    b.text('tv/Renumbered/Season 1/season.nfo', '<season><seasonname>Named Season</seasonname><plot>Season plot</plot><year>2011</year></season>')
    b.text('tv/Versioned/tvshow.nfo', '<tvshow><title>Versioned</title><status>Canceled</status><airs_dayofweek>Friday</airs_dayofweek>'
                                      '<airs_time>20:00</airs_time><runtime>45</runtime><namedseason number="1">Opening Year</namedseason></tvshow>')
    b.copy(poster, 'tv/Flat/season02-poster.png', 'tv/Flat/folder.jpg', 'tv/Seasons/S02/folder.png', 'tv/Seasons/season-specials-poster.png')


def rare_music(b: Builder) -> None:
    poster = b.parts / 'poster.png'
    plain = b.parts / 'plain.mp3'
    ffmpeg('-f', 'lavfi', '-i', 'sine=frequency=610', '-t', 3, '-c:a', 'libmp3lame', '-map_metadata', '-1', plain)
    b.copy(plain, 'music/No Tags Artist/No Tags Album/01 - Song.mp3', 'music/No Tags Artist/No Tags Album/02 - Other.mp3',
           'music/Deep Artist/Deep Album/Disc 1/01.mp3', 'music/Deep Artist/Deep Album/Disk 2/01.mp3')
    b.copy(poster, 'music/No Tags Artist/No Tags Album/folder.jpg', 'music/No Tags Artist/folder.jpg', 'music/No Tags Artist/backdrop.jpg')
    for index, artist in enumerate(('Ann / Bo', 'Ann feat. Cy', 'AC/DC', 'Dee & Eve'), 1):
        b.song(f'music/Splits/Splits/{index:02}.mp3', 600 + index,
               {'title': f'Split {index}', 'artist': artist, 'album_artist': 'Splits', 'album': 'Splits', 'track': f'{index}/9',
                'genre': ('Rock/Pop', 'Folk, Blues', 'Metal|Punk', 'Jazz')[index - 1], 'date': ('2001', '2002-03', '', '1999-12-31')[index - 1]},
               codec='libmp3lame')
    b.text('music/Splits/Splits/album.nfo', '<album><title>Splits Named</title><review>Album review</review><year>2003</year><genre>Named</genre></album>')
    b.text('music/Splits/artist.nfo', '<artist><name>Splits</name><biography>Artist story</biography><genre>Story</genre></artist>')


def rare_files(b: Builder) -> None:
    photo = b.parts / 'Beach.jpg'
    b.copy(photo, 'Photos/Trip/Day 2/Hill.JPG', 'Photos/Trip/Day 2/folder.jpg', 'Photos/Root Photo.jpg')
    # Not in a folder called Clips: Jellyfin 12.4 takes that for extras, makes the film its own extra and scans forever.
    b.copy(b.parts / 'base.mp4', 'Photos/Trip/Day 2/Walk (2015).mp4', 'Photos/Reels/One-cd1.mp4', 'Photos/Reels/One-cd2.mp4')
    b.text('Books/Loose Book (2001).pdf', '%PDF-1.4\n%%EOF\n')
    b.text('Books/Series Name/01 - First Volume (1999).cbz', '')


def build(media: Path, parts: Path) -> None:
    builder = Builder(media, parts)
    for make in (movies, shows, music, files, rare_movies, rare_shows, rare_music, rare_files):
        make(builder)
    # Fixed modification times, one per file, so both copies and every run agree on them.
    for index, path in enumerate(sorted(p for p in media.rglob('*') if p.is_file())):
        os.utime(path, (EPOCH + index * 60, EPOCH + index * 60))
