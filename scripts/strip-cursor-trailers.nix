{
  pkgs ? import <nixpkgs> { },
}:
pkgs.stdenv.mkDerivation {
  pname = "strip-cursor-trailers";
  version = "0";
  src = ./strip-cursor-trailers.rs;
  dontUnpack = true;
  nativeBuildInputs = [ pkgs.rustc ];
  buildPhase = ''
    rustc --edition=2021 -C opt-level=2 -o strip-cursor-trailers "$src"
  '';
  installPhase = ''
    install -Dm755 strip-cursor-trailers "$out/bin/strip-cursor-trailers"
  '';
  doCheck = true;
  checkPhase = ''
    rustc --edition=2021 --test -o strip-cursor-trailers-test "$src"
    ./strip-cursor-trailers-test
  '';
}
