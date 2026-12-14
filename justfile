id := "st.lynx.plugins.opendeck-ampgd6.sdPlugin"
image := "ghcr.io/rust-cross/cargo-zigbuild:sha-eba2d7e"
# As the current user, so root doesn't end up owning target/
docker := "docker run --rm --user $(id -u):$(id -g) -e HOME=/tmp -v $(pwd):/io -w /io " + image

release: bump package tag

package: build-linux build-mac build-win collect zip

bump next=`git cliff --bumped-version | tr -d "v"`:
    git diff --cached --exit-code

    echo "We will bump version to {{next}}, press any key"
    read ans

    sed -i 's/"Version": ".*"/"Version": "{{next}}"/g' manifest.json
    sed -i 's/^version = ".*"$/version = "{{next}}"/g' Cargo.toml

tag next=`git cliff --bumped-version`:
    echo "Generating changelog"
    git cliff -o CHANGELOG.md --tag {{next}}

    echo "We will now commit the changes, please review before pressing any key"
    read ans

    git add .
    git commit -m "chore(release): {{next}}"
    git tag "{{next}}"

build-linux:
    {{docker}} cargo zigbuild --release --target x86_64-unknown-linux-gnu --target-dir target/plugin-linux

build-mac:
    {{docker}} cargo zigbuild --release --target universal2-apple-darwin --target-dir target/plugin-mac

# Only the installation of mingw-w64 needs root
build-win:
    docker run --rm -e HOME=/tmp -v $(pwd):/io -w /io {{image}} sh -c "apt-get update -qq && apt-get install -y -qq mingw-w64 > /dev/null 2>&1 && setpriv --reuid=$(id -u) --regid=$(id -g) --clear-groups cargo zigbuild --release --target x86_64-pc-windows-gnu --target-dir target/plugin-win"

clean:
    rm -rf target/

collect:
    rm -rf build
    mkdir -p build/{{id}}
    cp -r assets propertyInspector build/{{id}}
    cp manifest.json build/{{id}}
    cp target/plugin-linux/x86_64-unknown-linux-gnu/release/opendeck-ampgd6 build/{{id}}/opendeck-ampgd6-linux
    cp target/plugin-mac/universal2-apple-darwin/release/opendeck-ampgd6 build/{{id}}/opendeck-ampgd6-mac
    cp target/plugin-win/x86_64-pc-windows-gnu/release/opendeck-ampgd6.exe build/{{id}}/opendeck-ampgd6-win.exe

[working-directory: "build"]
zip:
    zip -r opendeck-ampgd6.plugin.zip {{id}}/

# Linux ARM64 (e.g. Raspberry Pi 4/5 on a 64-bit OS). Shipped as a separate archive
# because manifest.json has a single CodePathLin, so it can't hold both Linux binaries.
package-rpi: build-rpi collect-rpi zip-rpi

build-rpi:
    {{docker}} cargo zigbuild --release --target aarch64-unknown-linux-gnu --target-dir target/plugin-rpi

collect-rpi:
    rm -rf build-rpi
    mkdir -p build-rpi/{{id}}
    cp -r assets propertyInspector build-rpi/{{id}}
    cp manifest.json build-rpi/{{id}}
    cp target/plugin-rpi/aarch64-unknown-linux-gnu/release/opendeck-ampgd6 build-rpi/{{id}}/opendeck-ampgd6-linux

[working-directory: "build-rpi"]
zip-rpi:
    zip -r opendeck-ampgd6-rpi.plugin.zip {{id}}/
