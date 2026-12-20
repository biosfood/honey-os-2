{
  description = "honey-os-2: i386 hobby kernel, musl-based C userland and Rust drivers";

  # Same channel as the system config (~/projects/nixos).
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
  # The Rust userland builds std itself (-Z build-std), which needs a nightly with rust-src.
  inputs.rust-overlay = {
    url = "github:oxalica/rust-overlay";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    { nixpkgs, rust-overlay, ... }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };

      # Bare-metal i686-elf-gcc/ld/ar without a libc (like the AUR i686-elf-gcc on yoga).
      # Not `.gcc`: that wrapper links newlib's libc.a, which beats musl in userland links
      # (undefined _exit/kill/getpid). Libc comes from build/musl/bin/musl-gcc instead.
      crossCC = pkgs.pkgsCross.i686-embedded.buildPackages.gccWithoutTargetLibc;

      # Pinned through flake.lock; `nix flake update rust-overlay` moves to a newer nightly.
      rust = pkgs.rust-bin.selectLatestNightlyWith (
        toolchain:
        toolchain.default.override {
          extensions = [
            "rust-src"
            "rust-analyzer"
          ];
        }
      );
    in
    {
      devShells.${system}.default = pkgs.mkShell {
        packages = [
          crossCC
          rust
          pkgs.nasm
          pkgs.gnumake
          pkgs.qemu # qemu-system-i386
          pkgs.grub2 # grub-mkrescue (i386-pc)
          pkgs.xorriso # used by grub-mkrescue
          pkgs.mtools
          pkgs.dosfstools
          pkgs.gdb
          pkgs.bison # bash-5.3 cross build
          pkgs.clang-tools # clangd, reads compile_flags.txt
        ];

        # The Makefile in src/userland-rust calls `cargo +nightly` (rustup syntax);
        # here the nightly from rust-overlay is the only cargo on PATH.
        CARGO_CMD = "cargo";
      };
    };
}
