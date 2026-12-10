{ self, pkgs, lib, ... }@args:

import ./nix-build.nix {
  flakeOutput = "example-install";
  inputsFrom = [ pkgs.example-install ];
  cmdline = "bin/main";
  expectedStdout = "Hello shared-lib example!";
} args
