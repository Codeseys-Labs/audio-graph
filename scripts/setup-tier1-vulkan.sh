#!/usr/bin/env bash
# Run from GITHUB_WORKSPACE. The cache contains the original LunarG artifact,
# so both cold downloads and cache hits are checked against the published SHA.
set -euo pipefail
version=1.4.350.0
case "$RUNNER_OS/$RUNNER_ARCH" in
  Linux/X64)
    platform=linux
    file=vulkan_sdk.tar.xz
    sha=b65f068ab36263559da49d7cacd7e7b9df23824ca8b68ccc522a2b06f5725df2
    ;;
  Windows/X64)
    platform=windows
    file=vulkan_sdk.exe
    sha=855b27ba05d2d8119c5114c5d4ff870ca38f2c632b11e1bb9923b9b7e6ecfe7b
    ;;
  *) echo "Unsupported Vulkan SDK runner: $RUNNER_OS/$RUNNER_ARCH" >&2; exit 1 ;;
esac

archive=".vulkan-download/$file"
mkdir -p .vulkan-download
if [[ ! -f "$archive" ]]; then
  curl --fail --silent --show-error --location --retry 3 \
    "https://sdk.lunarg.com/sdk/download/$version/$platform/$file" --output "$archive"
fi
echo "$sha  $archive" | sha256sum --check

if [[ "$platform" == windows ]]; then
  VULKAN_SDK="$(cygpath -am "$PWD/vulkan-sdk")"
  "$archive" --root "$VULKAN_SDK" --accept-licenses --default-answer --confirm-command install copy_only=1
  "$VULKAN_SDK/Bin/glslc.exe" --version
  echo "$VULKAN_SDK/Bin" >> "$GITHUB_PATH"
  # Avoid deeply nested MSBuild project and tracking-log paths in ggml.
  echo "CMAKE_GENERATOR=Ninja" >> "$GITHUB_ENV"
else
  tar -xJf "$archive" "$version/setup-env.sh" "$version/x86_64"
  # The SDK's loader is under lib/VulkanLoader, outside the default lib path.
  source "$version/setup-env.sh" --set-dep-ld
  "$VULKAN_SDK/bin/glslc" --version
  echo "$VULKAN_SDK/bin" >> "$GITHUB_PATH"
  echo "LD_LIBRARY_PATH=$LD_LIBRARY_PATH" >> "$GITHUB_ENV"
  echo "CMAKE_PREFIX_PATH=$CMAKE_PREFIX_PATH" >> "$GITHUB_ENV"
fi
echo "VULKAN_SDK=$VULKAN_SDK" >> "$GITHUB_ENV"
