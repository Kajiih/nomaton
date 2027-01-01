{
  lib,
  rustPlatform,
  git,
  jujutsu,
  python3,
}:
let
  manifest = (lib.importTOML ./Cargo.toml).package;
  fs = lib.fileset;
  noPycache = fs.fileFilter (file: file.name != "__pycache__" && !(lib.hasSuffix ".pyc" file.name));
  cleanPlugin = fs.intersection (noPycache ./plugin) ./plugin;
in
rustPlatform.buildRustPackage {
  pname = manifest.name;
  inherit (manifest) version;

  src = fs.toSource {
    root = ./.;
    fileset = fs.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      (noPycache ./crates)
      (noPycache ./tests)
      cleanPlugin
    ];
  };

  cargoLock.lockFile = ./Cargo.lock;

  nativeCheckInputs = [
    git
    jujutsu
    python3
  ];

  # Provide a writable HOME for `jj` config lookup inside the Nix build sandbox.
  preCheck = ''
    export HOME="$TMPDIR"
  '';

  postCheck = ''
    PYTHONDONTWRITEBYTECODE=1 python3 -m unittest tests/test_workflow_shim.py
  '';

  passthru.plugin = fs.toSource {
    root = ./plugin;
    fileset = cleanPlugin;
  };

  meta = {
    inherit (manifest) description;
    license = lib.licenses.mit;
    mainProgram = "nomaton";
  };
}
