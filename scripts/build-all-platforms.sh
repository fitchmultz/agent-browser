#!/bin/bash
set -euo pipefail

# Build agent-browser for all platforms using Docker
# Usage: ./scripts/build-all-platforms.sh

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(dirname "$SCRIPT_DIR")"
OUTPUT_DIR="$PROJECT_ROOT/bin"

# Colors (respect NO_COLOR and non-TTY stdout)
if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
    RED='\033[0;31m'
    GREEN='\033[0;32m'
    YELLOW='\033[1;33m'
    NC='\033[0m' # No Color
else
    RED=''
    GREEN=''
    YELLOW=''
    NC=''
fi

echo -e "${YELLOW}Building agent-browser for all platforms...${NC}"
echo ""

# Ensure output directory exists
mkdir -p "$OUTPUT_DIR"

# Build the Docker image if needed
echo -e "${YELLOW}Building Docker cross-compilation image...${NC}"
docker build --platform linux/amd64 -t agent-browser-builder -f "$PROJECT_ROOT/docker/Dockerfile.build" "$PROJECT_ROOT"

# Function to build for a target
build_target() {
    local rust_target=$1
    local build_target=$2
    local output_name=$3

    echo -e "${YELLOW}Building for ${build_target}...${NC}"

    docker run --rm \
        --platform linux/amd64 \
        -v "$PROJECT_ROOT/cli:/build" \
        -v "$OUTPUT_DIR:/output" \
        agent-browser-builder \
        -c 'set -euo pipefail
            rust_target=$1
            build_target=$2
            output_name=$3
            tmp=
            cleanup() {
                trap - EXIT INT TERM
                if [ -n "$tmp" ]; then
                    rm -f -- "$tmp"
                fi
            }
            trap cleanup EXIT
            trap "exit 130" INT
            trap "exit 143" TERM
            cargo zigbuild --release --locked --target "$build_target"
            source_path="/build/target/${rust_target}/release/agent-browser"
            tmp="$(mktemp "/output/.${output_name}.XXXXXX")"
            cp -- "$source_path" "$tmp"
            chmod 0755 "$tmp"
            mv -f -- "$tmp" "/output/${output_name}"
            tmp=' _ "$rust_target" "$build_target" "$output_name"

    if [ -f "$OUTPUT_DIR/$output_name" ]; then
        echo -e "${GREEN}✓ Built ${output_name}${NC}"
    else
        echo -e "${RED}✗ Failed to build ${output_name}${NC}"
        return 1
    fi
}

# Build for each supported Linux platform (macOS builds run natively on macOS)
# Linux x64
build_target "x86_64-unknown-linux-gnu" "x86_64-unknown-linux-gnu.2.28" "agent-browser-linux-x64"

# Linux ARM64
build_target "aarch64-unknown-linux-gnu" "aarch64-unknown-linux-gnu.2.28" "agent-browser-linux-arm64"

# Linux musl x64 (Alpine)
build_target "x86_64-unknown-linux-musl" "x86_64-unknown-linux-musl" "agent-browser-linux-musl-x64"

# Linux musl ARM64 (Alpine)
build_target "aarch64-unknown-linux-musl" "aarch64-unknown-linux-musl" "agent-browser-linux-musl-arm64"

echo ""
echo -e "${GREEN}Build complete!${NC}"
echo ""
echo "Binaries are in: $OUTPUT_DIR"
ls -la "$OUTPUT_DIR"/agent-browser-*
