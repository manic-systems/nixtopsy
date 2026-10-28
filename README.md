# nixtopsy

Interactively dissect your Nix closures.

## Install

nixtopsy requires Nix 2.35 or newer.

Add this flake as an input to your system config:

```nix
{
  inputs.nixtopsy = {
    url = "github:amaanq/nixtopsy";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = { self, nixpkgs, nixtopsy, ... }: {
    nixosConfigurations.${host} = nixpkgs.lib.nixosSystem {
      modules = [
        ({ pkgs, system, ... }: {
          environment.systemPackages = [ nixtopsy.packages.${system}.default ];
        })
      ];
    };
  };
}
```

Or build locally:

```sh
nix build
./result/bin/nixtopsy
```

Or, if you just want it on your system imperatively:

```sh
nix profile install github:amaanq/nixtopsy
```

## Usage

```sh
# Default roots: ~/.nix-profile and /var/run/current-system
nixtopsy

# A specific store path
nixtopsy /nix/store/...-hello-2.12.3

# A flake reference (this will evaluate and uses the realized output)
nixtopsy 'nixpkgs#hello'
nixtopsy '.#nixosConfigurations.<host>.config.system.build.toplevel'

# Every generation of a profile. The title shows the most that deleting all but
# the current one can free, and the retained view shows what each frees alone.
nixtopsy --profile /nix/var/nix/profiles/system

# Print the dependency graph as Graphviz DOT
nixtopsy --dot 'nixpkgs#hello'

# Every path's sizes, references and dominator as JSON
nixtopsy --json 'nixpkgs#hello' | jq '.paths | max_by(.retainedSize)'

# Inspect build-time deps instead of the realized closure
nixtopsy --derivation '.#'

# Query a remote/binary cache without downloading
nix eval --raw 'nixpkgs#<some-package>.outPath' \
  | xargs -o nixtopsy --store https://cache.nixos.org
```

## Shell Completions

The Nix package installs completions for Bash, Zsh, Fish and Nushell. To set
completions up by hand, source the script nixtopsy prints.

| Shell  | Setup                                                            |
|--------|------------------------------------------------------------------|
| bash   | `source <(COMPLETE=bash nixtopsy)`                               |
| zsh    | `COMPLETE=zsh nixtopsy > ~/.zfunc/_nixtopsy`, with it in `fpath` |
| fish   | `COMPLETE=fish nixtopsy \| source`                               |
| nu     | `COMPLETE=nu nixtopsy \| save nixtopsy.nu`, then `source` it     |
| elvish | `eval (env COMPLETE=elvish nixtopsy \| slurp)`                   |

## Keybindings

| Key             | Action                                                         |
| --------------- | -------------------------------------------------------------- |
| `hjkl` / arrows | Navigate panes                                                 |
| `j`/`k`         | Move selection up/down                                         |
| `h`/`l`         | Move between parent/child panes                                |
| `PgUp`/`PgDn`   | Page through long lists                                        |
| `s`             | Cycle sort order (closure size → retained size → alphabetical) |
| `r`             | Toggle the references and retained views                       |
| `w`             | Show why-depends modal                                         |
| `g`             | Show the GC roots keeping the selected path alive              |
| `/`             | Search by name                                                 |
| `y`             | Yank selected store path to clipboard                          |
| `?`             | Show help                                                      |
| `q` / `Esc`     | Quit or close modal                                            |

## Glossary

- **NAR Size** - size of the store path itself.
- **Closure Size** - total size of the store path and all transitive dependencies.
- **Retained Size** - size that disappears from the closure if this path is removed.
  This is useful for finding what's actually pulling weight in your system.

## Retained view

Pressing `r` switches from direct store references to the dominator tree, where
a path's children are the paths that only it keeps alive. Because every path
appears once, each subtree sums to its parent's retained size without
double-counting shared dependencies. Paths kept alive by multiple roots stay at
the top level, since removing any single root wouldn't free them.

## GC roots

Pressing `g` shows the GC roots keeping the selected path alive, including
profile and `result` links under `/nix/var/nix/gcroots` and running processes
that reference it. `nixtopsy` scans these directly first, which can't see other
users' processes, then swaps in the full list once `nix-store --gc
--print-roots` answers. Only roots in the loaded closure are checked.

## Development

```sh
nix develop
cargo build --release
cargo test
cargo clippy --all-targets
```

## License

[MIT](LICENSE)
