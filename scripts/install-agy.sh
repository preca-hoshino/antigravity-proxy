#!/bin/sh
set -eu
case $(uname -m) in
 x86_64) path=linux-x64/cli_linux_x64.tar.gz; sha=de52a594377781005cf96e28736e15f9e198abec6c473a366ada3c96072798d37a6327c8af4e6297e9bada5f3a1419c686588d85d09ac59a38335525d99dc868;;
 aarch64) path=linux-arm/cli_linux_arm64.tar.gz; sha=9d8cd240217558b6bfd78d1128f61972266e2da8461f1c0a099e211042847863c50bc9873232f3927b123901585faa8513375b614cd4318817452b41562f0e83;;
 *) exit 1;;
esac
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
curl -fsSL --retry 3 --max-time 180 "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.30-6546581994995712/$path" -o "$d/agy.tgz"
echo "$sha  $d/agy.tgz" | sha512sum -c -
tar xzf "$d/agy.tgz" -C "$d" antigravity
install -m755 "$d/antigravity" /usr/local/bin/agy
agy acp --help >/dev/null
