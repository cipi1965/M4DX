# Source this: puts the project's toolchains on PATH.
export LLVM_MINGW="$HOME/Developer/toolchains/llvm-mingw-20261202-ucrt-macos-universal"
export PATH="$LLVM_MINGW/bin:$PATH"
# Metal Shader Converter (extracted from Apple's pkg, not installed system-wide). 3.0 kept as fallback.
export MSC_ROOT="$HOME/Developer/toolchains/msc-4.0b3"
export PATH="$MSC_ROOT/bin:$PATH"
