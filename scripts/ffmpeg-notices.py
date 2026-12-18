#!/usr/bin/env python3
"""Writes licenses/ffmpeg.txt: where the source of the bundled ffmpeg builds is, what
is compiled into them, and the license text of each of those libraries.

Run it after replacing a binary in app/vicomp/vendor/ffmpeg/, once the builds and
versions below match. They come from versions.txt on the macOS build's download page
and from README.txt in the Windows archive.
"""

import base64
import concurrent.futures
import pathlib
import subprocess

HEADER = """\
FFmpeg in Vicomp
================

Vicomp runs the `ffmpeg` program that ships next to it as a separate process. These
are builds made by others, unmodified except that the code signature of the macOS ones
is replaced. They are licensed as a whole under the GNU General Public License, version
3 or later. Its text is in the LICENSE file shipped with Vicomp.

macOS (Apple Silicon and Intel): ffmpeg 9.1, built by Martin Riedl
  Build         https://ffmpeg.martin-riedl.de/
  FFmpeg source https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz
  Build scripts, which fetch every library listed below
                https://git.martin-riedl.de/ffmpeg/build-script/src/commit/MAC_COMMIT

Windows (x64): ffmpeg 9.1 "essentials", built by Gyan Doshi
  Build         https://github.com/GyanD/codexffmpeg/releases/tag/9.1
  FFmpeg source https://github.com/FFmpeg/FFmpeg/commit/74e4393595
  Build notes   https://www.gyan.dev/ffmpeg/builds/
"""
# The build scripts as they were when the macOS builds were made.
MAC_COMMIT = "78d7b7d9ff77fe8442c727636c0386a8a23b6adf"

GH = "https://raw.githubusercontent.com/"
VL = "https://code.videolan.org/videolan/"
FD = "https://gitlab.freedesktop.org/"

# name, version in the macOS builds, version in the Windows build, license, project,
# license file. "-": not in that build. "yes": in it, but the builder gives no version.
LIBRARIES = [
    ("AMF headers", "-", "1.5.3", "MIT", "https://github.com/GPUOpen-LibrariesAndSDKs/AMF", GH + "GPUOpen-LibrariesAndSDKs/AMF/HEAD/LICENSE.txt"),
    ("aom", "3.15.3", "3.15.3-196-ge0425ecc02", "BSD-2-Clause", "https://aomedia.googlesource.com/aom", "https://aomedia.googlesource.com/aom/+/HEAD/LICENSE?format=TEXT"),
    ("AviSynth+ headers", "-", "3.7.6-82-gb5ec8855", "GPL-2.0-or-later", "https://github.com/AviSynth/AviSynthPlus", GH + "AviSynth/AviSynthPlus/HEAD/distrib/gpl.txt"),
    ("bzip2", "-", "yes", "bzip2-1.0.6", "https://sourceware.org/bzip2/", "https://sourceware.org/git/?p=bzip2.git;a=blob_plain;f=LICENSE;hb=HEAD"),
    ("cairo", "-", "1.18.6-9-g07adef44b", "LGPL-2.1 or MPL-1.1", FD + "cairo/cairo", FD + "cairo/cairo/-/raw/master/COPYING"),
    ("curl", "-", "8.23.0-379-g9637d6b844", "curl", "https://github.com/curl/curl", GH + "curl/curl/HEAD/COPYING"),
    ("dav1d", "1.5.4", "-", "BSD-2-Clause", VL + "dav1d", VL + "dav1d/-/raw/master/COPYING"),
    ("fontconfig", "2.17.1", "yes", "MIT-style", FD + "fontconfig/fontconfig", FD + "fontconfig/fontconfig/-/raw/main/COPYING"),
    ("FreeType", "2.13.0", "2.15.0-30-gdbb00e52", "FTL", FD + "freetype/freetype", FD + "freetype/freetype/-/raw/master/docs/FTL.TXT"),
    ("FriBidi", "1.0.18", "1.0.18", "LGPL-2.1-or-later", "https://github.com/fribidi/fribidi", GH + "fribidi/fribidi/HEAD/COPYING"),
    ("game-music-emu", "-", "0.6.3-250-g8238afd", "LGPL-2.1-or-later", "https://github.com/libgme/game-music-emu", GH + "libgme/game-music-emu/HEAD/license.txt"),
    ("GMP", "-", "yes", "LGPL-3.0-or-later", "https://gmplib.org/", GH + "FFmpeg/FFmpeg/HEAD/COPYING.LGPLv3"),
    ("GnuTLS", "-", "yes", "LGPL-2.1-or-later", "https://gitlab.com/gnutls/gnutls", GH + "FFmpeg/FFmpeg/HEAD/COPYING.LGPLv2.1"),
    ("gsm", "-", "1.0.24", "TU-Berlin-2.0", "https://www.quut.com/gsm/", GH + "timothytylee/libgsm/HEAD/COPYRIGHT"),
    ("HarfBuzz", "14.4.0", "15.1.0-143-g7621b1cf", "MIT-style", "https://github.com/harfbuzz/harfbuzz", GH + "harfbuzz/harfbuzz/HEAD/COPYING"),
    ("LAME", "4.0", "4.0", "LGPL-2.0-or-later", "https://lame.sourceforge.io/", GH + "kcat/openal-soft/HEAD/COPYING"),
    ("libass", "0.17.5", "0.17.5-25-g21b5a54", "ISC", "https://github.com/libass/libass", GH + "libass/libass/HEAD/COPYING"),
    ("libbluray", "1.5.0", "-", "LGPL-2.1-or-later", VL + "libbluray", VL + "libbluray/-/raw/master/COPYING"),
    ("libiconv", "macOS's own", "yes", "LGPL-2.1-or-later", "https://www.gnu.org/software/libiconv/", GH + "FFmpeg/FFmpeg/HEAD/COPYING.LGPLv2.1"),
    ("libklvanc", "1.7.0", "-", "LGPL-2.1-or-later", "https://github.com/stoth68000/libklvanc", GH + "FFmpeg/FFmpeg/HEAD/COPYING.LGPLv2.1"),
    ("libogg", "yes", "yes", "BSD-3-Clause", "https://github.com/xiph/ogg", GH + "xiph/ogg/HEAD/COPYING"),
    ("libssh", "-", "0.12.2", "LGPL-2.1-or-later", "https://www.libssh.org/", "https://gitlab.com/libssh/libssh-mirror/-/raw/master/COPYING"),
    ("libva", "-", "2.11.0.pre1-281-gf052e984", "MIT", "https://github.com/intel/libva", GH + "intel/libva/HEAD/COPYING"),
    ("libvpl", "-", "2.17.0-2-g412c5cf", "MIT", "https://github.com/intel/libvpl", GH + "intel/libvpl/HEAD/LICENSE"),
    ("libvpx", "1.17.0", "1.17.0-100-ge019cffb8", "BSD-3-Clause", "https://github.com/webmproject/libvpx", GH + "webmproject/libvpx/HEAD/LICENSE"),
    ("libwebp", "1.6.0", "1.6.0-398-g7c382bd", "BSD-3-Clause", "https://github.com/webmproject/libwebp", GH + "webmproject/libwebp/HEAD/COPYING"),
    ("libxml2", "2.15.4", "yes", "MIT", "https://gitlab.gnome.org/GNOME/libxml2", "https://gitlab.gnome.org/GNOME/libxml2/-/raw/master/Copyright"),
    ("nv-codec-headers", "-", "13.1.15.0-4-gf205307", "MIT", "https://github.com/FFmpeg/nv-codec-headers", GH + "FFmpeg/nv-codec-headers/HEAD/include/ffnvcodec/nvEncodeAPI.h#comment"),
    ("OpenAL Soft", "-", "255a0e2785", "LGPL-2.0-or-later", "https://github.com/kcat/openal-soft", GH + "kcat/openal-soft/HEAD/COPYING"),
    ("opencore-amr", "-", "0.1.6", "Apache-2.0", "https://sourceforge.net/projects/opencore-amr/", GH + "BelledonneCommunications/opencore-amr/HEAD/opencore/NOTICE"),
    ("OpenH264", "2.6.0", "-", "BSD-2-Clause", "https://github.com/cisco/openh264", GH + "cisco/openh264/HEAD/LICENSE"),
    ("OpenJPEG", "2.5.4", "2.5.4", "BSD-2-Clause", "https://github.com/uclouvain/openjpeg", GH + "uclouvain/openjpeg/HEAD/LICENSE"),
    ("OpenMPT", "-", "0.2.6774-beta20-11233-g8ec17a9c", "BSD-3-Clause", "https://github.com/OpenMPT/openmpt", GH + "OpenMPT/openmpt/HEAD/LICENSE"),
    ("OpenSSL", "3.6.5", "-", "Apache-2.0", "https://github.com/openssl/openssl", GH + "openssl/openssl/HEAD/LICENSE.txt"),
    ("Opus", "1.6.1", "1.6.1-101-g0145a624", "BSD-3-Clause", "https://github.com/xiph/opus", GH + "xiph/opus/HEAD/COPYING"),
    ("rav1e", "0.8.1", "-", "BSD-2-Clause", "https://github.com/xiph/rav1e", GH + "xiph/rav1e/HEAD/LICENSE"),
    ("Rubber Band", "-", "4.0.0-2-ge4296ac", "GPL-2.0-or-later", "https://github.com/breakfastquay/rubberband", GH + "breakfastquay/rubberband/HEAD/COPYING"),
    ("SDL", "2.32.10", "3.4.0-1837-gfda4ece27", "Zlib", "https://github.com/libsdl-org/SDL", GH + "libsdl-org/SDL/HEAD/LICENSE.txt"),
    ("Snappy", "1.2.2", "-", "BSD-3-Clause", "https://github.com/google/snappy", GH + "google/snappy/HEAD/COPYING"),
    ("Speex", "-", "1.2.1-58-g09b569d", "BSD-3-Clause", "https://github.com/xiph/speex", GH + "xiph/speex/HEAD/COPYING"),
    ("SRT", "1.5.7", "1.5.7-25-g80e0bc4", "MPL-2.0", "https://github.com/Haivision/srt", GH + "Haivision/srt/HEAD/LICENSE"),
    ("SVT-AV1", "4.2.0", "-", "BSD-3-Clause-Clear", "https://gitlab.com/AOMediaCodec/SVT-AV1", "https://gitlab.com/AOMediaCodec/SVT-AV1/-/raw/master/LICENSE.md"),
    ("Theora", "1.2.0", "1.2.0alpha1-224-g28fd5ec", "BSD-3-Clause", "https://github.com/xiph/theora", GH + "xiph/theora/HEAD/COPYING"),
    ("VapourSynth headers", "-", "R82-2-gdfe97e09", "LGPL-2.1-or-later", "https://github.com/vapoursynth/vapoursynth", GH + "FFmpeg/FFmpeg/HEAD/COPYING.LGPLv2.1"),
    ("vid.stab", "-", "1.1.0-291-ge2445c4", "LGPL-2.1-or-later", "https://github.com/georgmartius/vid.stab", GH + "georgmartius/vid.stab/e2445c4/COPYING.LESSER"),
    ("VMAF", "3.2.1", "3.2.1-71-ga6ed0f1", "BSD-2-Clause-Patent", "https://github.com/Netflix/vmaf", GH + "Netflix/vmaf/HEAD/LICENSE"),
    ("vo-amrwbenc", "-", "0.1.3-7-g884dd24", "Apache-2.0", "https://github.com/mstorsjo/vo-amrwbenc", GH + "mstorsjo/vo-amrwbenc/HEAD/NOTICE"),
    ("Vorbis", "1.3.7", "1.3.7-37-g1b75110b", "BSD-3-Clause", "https://github.com/xiph/vorbis", GH + "xiph/vorbis/HEAD/COPYING"),
    ("VVenC", "1.14.0", "-", "BSD-3-Clause-Clear", "https://github.com/fraunhoferhhi/vvenc", GH + "fraunhoferhhi/vvenc/HEAD/LICENSE.txt"),
    ("x264", "0.165", "0.165.3223", "GPL-2.0-or-later", VL + "x264", VL + "x264/-/raw/master/COPYING"),
    ("x265", "4.2", "4.3-107-g0aa41217", "GPL-2.0-or-later", "https://bitbucket.org/multicoreware/x265_git", GH + "FFmpeg/FFmpeg/HEAD/COPYING.GPLv2"),
    ("Xvid", "-", "1.3.7", "GPL-2.0-or-later", "https://labs.xvid.com/", GH + "FFmpeg/FFmpeg/HEAD/COPYING.GPLv2"),
    ("XZ Utils (liblzma)", "-", "yes", "0BSD", "https://github.com/tukaani-project/xz", GH + "tukaani-project/xz/HEAD/COPYING.0BSD"),
    ("ZeroMQ", "-", "4.3.5", "MPL-2.0", "https://github.com/zeromq/libzmq", GH + "zeromq/libzmq/HEAD/LICENSE"),
    ("zimg", "3.0.6", "3.0.6-253-g67e0603", "WTFPL", "https://github.com/sekrit-twc/zimg", GH + "sekrit-twc/zimg/HEAD/COPYING"),
    ("zlib", "1.3.2", "yes", "Zlib", "https://github.com/madler/zlib", GH + "madler/zlib/HEAD/LICENSE"),
    ("ZVBI", "0.2.35", "-", "LGPL-2.0-or-later", "https://github.com/zapping-vbi/zvbi", GH + "zapping-vbi/zvbi/HEAD/COPYING.md"),
]


def fetch(url):
    """The text at `url`. `#comment` keeps only the file's leading comment."""
    page, _, part = url.partition("#")
    text = subprocess.run(["curl", "-fsSL", "--retry", "2", "-m", "30", page], check=True, capture_output=True).stdout
    if "format=TEXT" in page:  # Gitiles only serves raw files base64-encoded.
        text = base64.b64decode(text)
    text = text.decode("utf-8", "replace").replace("\r\n", "\n").replace("\f", "")
    if "<html" in text[:500].lower():
        raise SystemExit(f"{url} is a web page, not a license")
    if part:
        text = text[: text.index("*/")].lstrip("/* \n")
    return "\n".join(line.rstrip() for line in text.strip().splitlines())


def main():
    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        texts = list(pool.map(lambda lib: fetch(lib[5]), LIBRARIES))

    # The same GPL/LGPL/MPL text comes back for several libraries: print it once.
    grouped = {}
    for lib, text in zip(LIBRARIES, texts):
        grouped.setdefault(" ".join(text.split()), (text, []))[1].append(lib[0])

    out = [HEADER.replace("MAC_COMMIT", MAC_COMMIT), "\nLibraries compiled into these builds\n" + "-" * 36 + "\n"]
    for name, mac, win, spdx, project, _ in LIBRARIES:
        out.append(f"{name}\n  macOS: {mac}   Windows: {win}\n  {spdx}   {project}\n")
    out.append("\nLicense texts\n" + "-" * 13 + "\n")
    for text, names in grouped.values():
        out.append("=" * 78 + "\n" + ", ".join(names) + "\n\n" + text + "\n")
    path = pathlib.Path(__file__).resolve().parent.parent / "licenses" / "ffmpeg.txt"
    path.write_text("\n".join(out), encoding="utf-8")
    print(f"{path}: {len(LIBRARIES)} libraries, {len(grouped)} license texts")


if __name__ == "__main__":
    main()
