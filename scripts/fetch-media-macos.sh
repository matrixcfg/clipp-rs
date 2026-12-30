#!/usr/bin/env bash
# This script is also shipped beside the archives for offline rebuilds.
set -euo pipefail

[[ $(uname -s) == Darwin ]]
arch=$(uname -m)
[[ $arch == arm64 || $arch == x86_64 ]]
here=$(cd "$(dirname "$0")" && pwd -P)
script="$here/fetch-media-macos.sh"
resources=
case ${1:-} in
    ''|--resources)
        if [[ $# != 0 ]]; then
            resources=$(cd "${2:?Missing application resources directory}" && pwd -P)
        fi
        cd "$here/.."
        mkdir -p target/media/archives
        cd target/media
        sources="$PWD/archives"
        ;;
    --rebuild)
        mkdir -p "${2:?Missing rebuild output directory}"
        cd "$2"
        sources=$here
        ;;
    *) echo "Usage: $0 [--resources directory | --rebuild directory]" >&2; exit 1 ;;
esac
export LC_ALL=C MACOSX_DEPLOYMENT_TARGET=15.0
work=$(mktemp -d /tmp/clipp-media.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
work=$(cd "$work" && pwd -P)

archives=()
fetch() {
    local file=$1 hash=$2 url=$3
    local path="$sources/$file"
    [[ ! -L $path && ! -d $path ]]
    if [[ ! -f $path ]] || ! echo "$hash  $path" | shasum -a 256 -c -; then
        if [[ $sources == "$here" ]]; then
            echo "Missing or corrupt bundled source: $file" >&2
            exit 1
        fi
        curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 "$url" -o "$work/$file"
        echo "$hash  $work/$file" | shasum -a 256 -c -
        mv -f "$work/$file" "$path"
    fi
    archives+=("$path")
}

ffmpeg=ffmpeg-9.1
revision=b35605ace3ddf7c1a5d67a2eb553f034aef41d55
x264=x264-$revision
x265=x265_4.4
aom=libaom-3.15.3
nasm=nasm-2.16.03

fetch "$ffmpeg.tar.xz" 1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433 \
    "https://ffmpeg.org/releases/$ffmpeg.tar.xz"
fetch "$x264.tar.gz" cd71a7515b0e9a012e1ac9b1f8415bebcaf6fc97d4db32286642ac4c0fbe24f9 \
    "https://codeload.github.com/mirror/x264/tar.gz/$revision"
fetch "$x265.tar.gz" b33b181351b004994cc02a92b4d24f389c2d666caf5edb8a96a43422e0989aee \
    "https://github.com/Multicorewareinc/x265/releases/download/4.4/$x265.tar.gz"
fetch "$aom.tar.gz" 12c01dc731ed7b5a999e28120b45bf58a002ba3435a4ba2cfbc1e084a27c9c04 \
    "https://storage.googleapis.com/aom-releases/$aom.tar.gz"
if [[ $arch == x86_64 ]]; then
    fetch "$nasm.tar.xz" 1412a1c760bbd05db026b6c0d1657affd6631cd0a63cddb6f73cc6d4aa616148 \
        "https://www.nasm.us/pub/nasm/releasebuilds/2.16.03/$nasm.tar.xz"
fi

build() (
    cd "$work"
    for archive in "${archives[@]}"; do tar -xf "$archive"; done
    jobs=$(sysctl -n hw.logicalcpu)
    prefix="$work/local"
    mkdir -p "$prefix/bin"
    export CC=clang CXX=clang++ ZERO_AR_DATE=1 SOURCE_DATE_EPOCH=1767225600
    export CFLAGS="-ffile-prefix-map=$work=." CXXFLAGS="-ffile-prefix-map=$work=."
    export PATH="$prefix/bin:$PATH" PKG_CONFIG_PATH= PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig"
    export CMAKE_BUILD_PARALLEL_LEVEL="$jobs"

    # Use the same assembler for all Intel SIMD implementations.
    if [[ $arch == x86_64 ]]; then
        (
            cd "$nasm"
            ./configure --prefix="$prefix"
            make -j"$jobs" nasm
            install -m755 nasm "$prefix/bin/"
        )
    fi

    (
        cd "$x264"
        ./configure --prefix="$prefix" --enable-static --enable-pic --disable-cli --disable-opencl
        make -j"$jobs" install-lib-static
    )

    common=(-G "Unix Makefiles" -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$prefix"
        -DCMAKE_OSX_ARCHITECTURES="$arch" -DCMAKE_OSX_DEPLOYMENT_TARGET="$MACOSX_DEPLOYMENT_TARGET")
    # x265's native multilib target merges the 8, 10 and 12-bit variants.
    cmake -S "$x265/source" -B hevc "${common[@]}" \
        -DENABLE_SHARED=OFF -DENABLE_CLI=OFF -DENABLE_PIC=ON -DENABLE_ASSEMBLY=ON \
        -DENABLE_MULTILIB=ON -DMULTILIB_ARCHIVER=/usr/bin/libtool
    cmake --build hevc --target install

    cmake -S "$aom" -B av1 "${common[@]}" \
        -DBUILD_SHARED_LIBS=OFF -DCONFIG_PIC=1 -DENABLE_NASM=ON -DCONFIG_AV1_HIGHBITDEPTH=1 \
        -DENABLE_DOCS=OFF -DENABLE_TESTS=OFF -DENABLE_TESTDATA=OFF -DENABLE_TOOLS=OFF \
        -DENABLE_EXAMPLES=OFF -DCONFIG_LIBYUV=0 -DCONFIG_WEBM_IO=0
    cmake --build av1 --target install

    cd "$ffmpeg"
    # pkg-config resolves only the static libraries built above. Keep the
    # temporary prefix out of FFmpeg's public configuration string.
    ./configure --cc=clang --cxx=clang++ --disable-autodetect \
        --enable-gpl --enable-version3 --enable-static --disable-shared \
        --disable-doc --disable-debug --disable-ffplay --disable-network \
        --disable-devices --enable-indev=lavfi --enable-pthreads --enable-zlib \
        --enable-audiotoolbox --enable-videotoolbox --enable-libx264 \
        --enable-libx265 --enable-libaom --pkg-config-flags=--static --extra-libs=-lc++
    make -j"$jobs" ffmpeg ffprobe
)

# A local (or CI) cache is reusable only for the same source pins, build
# recipe, native toolchain and unmodified outputs. Always re-run the probes.
{
    echo "$arch $MACOSX_DEPLOYMENT_TARGET"
    shasum -a 256 < "$script"
    clang --version
    xcrun --show-sdk-version
    cmake --version
    pkg-config --version
} > "$work/recipe"
for file in ffmpeg ffprobe .media-build; do [[ ! -L $file && ! -d $file ]]; done
stamp() {
    cat "$work/recipe"
    shasum -a 256 ffmpeg ffprobe
}
if [[ ! -x ffmpeg || ! -x ffprobe || ! -f .media-build ]] || ! stamp | cmp -s .media-build -; then
    build
    for tool in ffmpeg ffprobe; do mv -f "$work/$ffmpeg/$tool" "$tool"; done
fi
for tool in ffmpeg ffprobe; do
    lipo "$tool" -verify_arch "$arch"
    otool -L "$tool" | awk 'NR > 1 && $1 !~ /^\/(System\/Library|usr\/lib)\// {
        print "Unexpected media dependency: " $1 > "/dev/stderr"; exit 1
    }'
    "./$tool" -hide_banner -version
    "./$tool" -hide_banner -buildconf > "$work/configuration" 2>&1
    if grep -E '/Users/|clipp-media\.' "$work/configuration"; then
        echo "Build path leaked into $tool configuration" >&2
        exit 1
    fi
done

./ffmpeg -hide_banner -encoders > "$work/encoders"
for encoder in h264_videotoolbox hevc_videotoolbox libx264 libx265 libaom-av1 aac; do
    grep -F " $encoder " "$work/encoders" || { echo "Missing encoder: $encoder" >&2; exit 1; }
done
./ffmpeg -hide_banner -bsfs > "$work/bsfs"
grep -x setts "$work/bsfs" || { echo "Missing VideoToolbox timestamp filter" >&2; exit 1; }
./ffmpeg -hide_banner -filters > "$work/filters"
for filter in afftdn aformat amix asplit aresample pan volume scale pad setsar setparams format; do
    grep -F " $filter " "$work/filters" || { echo "Missing filter: $filter" >&2; exit 1; }
done

./ffmpeg -hide_banner -decoders > "$work/decoders"
grep -F ' libaom-av1 ' "$work/decoders"
# Verify 10-bit encoding and decoding with actual frames. An 8-bit-only
# libx265 build advertises the same codec name and silently converts input.
for codec in libx265 libaom-av1; do
    clip="$work/$codec.mp4"
    ./ffmpeg -v error -f lavfi -i color=size=128x128:rate=1 -frames:v 1 \
        -pix_fmt yuv420p10le -c:v "$codec" "$clip"
    test "$(./ffprobe -v error -show_entries stream=pix_fmt -of csv=p=0 "$clip")" = yuv420p10le
    ./ffmpeg -v error -xerror -i "$clip" -f null -
done
stamp > "$work/stamp"
mv -f "$work/stamp" .media-build

if [[ -n $resources ]]; then
    bundle="$resources/MediaSources"
    mkdir "$bundle"
    install -m644 "$script" "${archives[@]}" "$bundle/"
    for file in COPYING.GPLv2 COPYING.GPLv3 LICENSE.md; do
        tar -xOf "$sources/$ffmpeg.tar.xz" "$ffmpeg/$file" > "$bundle/FFmpeg-$file"
    done
    tar -xOf "$sources/$x264.tar.gz" "$x264/COPYING" > "$bundle/x264-COPYING"
    tar -xOf "$sources/$x265.tar.gz" "$x265/COPYING" > "$bundle/x265-COPYING"
    for file in LICENSE PATENTS AUTHORS; do
        tar -xOf "$sources/$aom.tar.gz" "$aom/$file" > "$bundle/libaom-$file"
    done
    for lib in fastfeat vector x86inc; do
        tar -xOf "$sources/$aom.tar.gz" "$aom/third_party/$lib/LICENSE" > "$bundle/libaom-$lib-LICENSE"
    done
    if [[ $arch == x86_64 ]]; then
        tar -xOf "$sources/$nasm.tar.xz" "$nasm/LICENSE" > "$bundle/NASM-LICENSE"
    fi
    {
        cat "$here/../packaging/macos/FFmpeg.txt"
        echo
        ./ffmpeg -hide_banner -L
        ./ffmpeg -hide_banner -buildconf
    } > "$resources/FFmpeg.txt" 2>&1
fi
