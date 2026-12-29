const RECIPE_API = 1;
// Recipe itself, with the Ginux it runs builds in. The two runtime images, their
// references, the list of allowed images and the shipped catalog stay files of the
// system: an update of Recipe never carries them.
//
// PACKAGE.version and the url and sha256 of SOURCES are filled in by whoever makes a
// system or publishes an update. Recipe starts nothing to install this.
const NEEDS = #{
    outputs: #{ system: "directory" },
    network: ["github.com:443", "release-assets.githubusercontent.com:443", "objects.githubusercontent.com:443"],
    network_max_bytes: 67108864,
};

const ABOUT = #{
    kind: "system",
    part_of_system: true,
    category: "utilities",
    details: "Recipe installs, updates and removes the software of this system, and builds it in a closed room of its own.",
    homepage: "https://github.com/LevitateOS/recipe",
    license: "MIT OR Apache-2.0",
};

const PACKAGE = #{ name: "recipe", version: "0.0.0", description: "The package manager of this system" };

const SOURCES = #{
    program: #{
        url: "https://github.com/LevitateOS/prebuilt/releases/download/unfilled/recipe.tar.gz",
        sha256: "0000000000000000000000000000000000000000000000000000000000000000",
        strip: false,
    },
};

const FILES = [
    ["usr/bin/recipe", "usr/bin/recipe", 0o755],
    ["usr/libexec/recipe/recipe-ginux-guard", "usr/libexec/recipe/recipe-ginux-guard", 0o755],
    ["usr/libexec/recipe/ginux", "usr/libexec/recipe/ginux", 0o755],
    ["usr/libexec/ginux/ginux-helper", "usr/libexec/ginux/ginux-helper", 0o755],
    ["usr/libexec/ginux/ginux-image", "usr/libexec/ginux/ginux-image", 0o755],
    ["usr/libexec/ginux/ginux-runtime", "usr/libexec/ginux/ginux-runtime", 0o755],
    ["usr/lib64/ginux/libginux_allocator.so", "usr/lib64/ginux/libginux_allocator.so", 0o755],
    ["etc/sudoers.d/recipe-ginux", "etc/sudoers.d/recipe-ginux", 0o440],
    ["etc/profile.d/recipe.sh", "etc/profile.d/recipe.sh", 0o644],
    ["usr/lib/environment.d/50-recipe.conf", "usr/lib/environment.d/50-recipe.conf", 0o644],
    ["usr/share/man/man1/recipe.1", "usr/share/man/man1/recipe.1", 0o644],
    ["usr/share/man/man5/recipe-recipe.5", "usr/share/man/man5/recipe-recipe.5", 0o644],
    ["usr/share/man/man7/recipe-helpers.7", "usr/share/man/man7/recipe-helpers.7", 0o644],
    ["usr/share/licenses/recipe/LICENSE-MIT", "usr/share/licenses/recipe/LICENSE-MIT", 0o644],
    ["usr/share/licenses/recipe/LICENSE-APACHE", "usr/share/licenses/recipe/LICENSE-APACHE", 0o644],
    ["usr/share/licenses/recipe/THIRD-PARTY-LICENSES.txt", "usr/share/licenses/recipe/THIRD-PARTY-LICENSES.txt", 0o644],
    ["usr/share/licenses/ginux/LICENSE", "usr/share/licenses/ginux/LICENSE", 0o644],
    ["usr/share/licenses/ginux/NOTICE", "usr/share/licenses/ginux/NOTICE", 0o644],
    ["usr/share/licenses/ginux/THIRD-PARTY-LICENSES.txt", "usr/share/licenses/ginux/THIRD-PARTY-LICENSES.txt", 0o644],
];
