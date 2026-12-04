{ pkgs ? import <nixpkgs> {} }:

pkgs.mkShell {
  buildInputs = [
    # Rust toolchain from nixpkgs.
    pkgs.cargo
    pkgs.rustc
    pkgs.clippy
    pkgs.rustfmt

    # Linker (`cc`) for Rust.
    pkgs.gcc

    # The HTTP client under test (`sync`, `update`).
    pkgs.curl

    # Release packaging (`cargo dist`).
    pkgs.cargo-dist

    # Mutation testing.
    pkgs.cargo-mutants

    # Lists the paths a command touches (`perf_access`, Linux only).
    pkgs.strace

    # Test runner with one summary line (`cargo nextest run`).
    pkgs.cargo-nextest
  ];

  shellHook = ''
    # Keep the registry cache in the project (gitignored), not in $HOME.
    export CARGO_HOME="$PWD/.cargo-home"

    echo "tsuzuki dev shell ready — $(rustc --version)"
  '';
}
