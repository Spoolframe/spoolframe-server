# contrib/systemd/spoolframe.service and spoolframe-seal.service, the units
# for hosts without the NixOS module, kept in step with the module's. In
# each file's [Service], every line of a compared key is the module's, in
# the module's order, and no more of them; every other active line is one
# of a few keys allowed to differ (the paths a host installs to). So a
# line taken out, changed, added after (`ProtectSystem=false`) or of a key
# the module does not set fails, as well as one missing. Then
# systemd-analyze verifies both files, with programs that exist here.
# (`systemd-analyze security --offline` needs /run/systemd, which a build
# has not: the VM test scores the module's unit.)
{
  pkgs,
  spoolframeModule,
}: let
  inherit (pkgs) lib;
  evaluated = import (pkgs.path + "/nixos/lib/eval-config.nix") {
    inherit (pkgs.stdenv.hostPlatform) system;
    modules = [
      spoolframeModule
      {
        nixpkgs.pkgs = pkgs;
        system.stateVersion = lib.trivial.release;
        services.spoolframe = {
          enable = true;
          # Never built: only the unit's options are read.
          package = pkgs.emptyDirectory;
          # The file's GPU lines are commented out: no GPU, as here.
          transcode.gpus = [];
        };
      }
    ];
  };
  services = evaluated.config.systemd.services;
  # Written on one line in the file, space-separated; other lists are a
  # line per item, as the order of SystemCallFilter's lines matters.
  oneLine = ["RestrictAddressFamilies"];
  value = v:
    if lib.isBool v
    then lib.boolToString v
    else toString v;
  # The module's lines for `keys` of `service`, key by key, in order.
  expected = name: service: keys:
    pkgs.writeText "${name}-lines" (lib.concatLines (lib.concatMap (key: let
        v = service.${key};
      in
        if lib.isList v && !(lib.elem key oneLine)
        then map (item: "${key}=${value item}") v
        else ["${key}=${lib.concatMapStringsSep " " value (lib.toList v)}"])
      keys));
  # Each unit: its file, the module's service, the keys compared, and the
  # keys whose lines may differ from the module's: where the program and
  # its config are on such a host.
  units = [
    {
      file = ../contrib/systemd/spoolframe.service;
      name = "spoolframe";
      compared = [
        "User"
        "Group"
        "Restart"
        "RestartSec"
        "Environment"
        "StateDirectory"
        "StateDirectoryMode"
        "CacheDirectory"
        "CacheDirectoryMode"
        "LoadCredentialEncrypted"
        "ProtectSystem"
        "ProtectHome"
        "PrivateTmp"
        "UMask"
        "PrivateDevices"
        "DevicePolicy"
        "PrivateUsers"
        "NoNewPrivileges"
        "ProtectKernelTunables"
        "ProtectKernelModules"
        "ProtectKernelLogs"
        "ProtectControlGroups"
        "ProtectClock"
        "ProtectHostname"
        "ProtectProc"
        "ProcSubset"
        "RestrictNamespaces"
        "RestrictRealtime"
        "RestrictSUIDSGID"
        "RemoveIPC"
        "LockPersonality"
        "RestrictAddressFamilies"
        "CapabilityBoundingSet"
        "SystemCallArchitectures"
        "SystemCallFilter"
        "SystemCallErrorNumber"
        "MemoryHigh"
        "MemoryMax"
        "TasksMax"
      ];
      allowed = ["ExecStart" "ExecReload"];
    }
    {
      file = ../contrib/systemd/spoolframe-seal.service;
      name = "spoolframe-seal";
      compared = [
        "Type"
        "Restart"
        "RestartSec"
        "TimeoutStartSec"
        "UMask"
        "PrivateNetwork"
        "PrivateTmp"
        "ProtectHome"
        "NoNewPrivileges"
        "ProtectKernelTunables"
        "ProtectKernelModules"
        "ProtectControlGroups"
      ];
      allowed = ["ExecStart"];
    }
  ];
  compare = unit: let
    service = services.${unit.name}.serviceConfig;
  in ''
    # ${unit.name}: [Service]'s active lines, `Key=value`.
    awk '/^\[/ { section = $0; next }
         section == "[Service]" && !/^[[:space:]]*(#|;|$)/ { print }' \
      ${unit.file} > ${unit.name}.lines
    # Each line's key is compared or allowed.
    while IFS= read -r line; do
      key=''${line%%=*}
      case " ${lib.concatStringsSep " " (unit.compared ++ unit.allowed)} " in
        *" $key "*) ;;
        *)
          echo "contrib/systemd/${unit.name}.service: $line: the module's unit does not set $key"
          failed=1
          ;;
      esac
    done < ${unit.name}.lines
    # The compared keys' lines, in the module's key order, each key's
    # lines in the file's order: exactly the module's.
    for key in ${lib.concatStringsSep " " unit.compared}; do
      grep -E "^$key=" ${unit.name}.lines || true
    done > ${unit.name}.compared
    if ! diff -u --label "the module's ${unit.name}" --label "contrib/systemd/${unit.name}.service" \
        ${expected unit.name service unit.compared} ${unit.name}.compared; then
      failed=1
    fi
  '';
in
  pkgs.runCommand "spoolframe-reference-unit" {nativeBuildInputs = [pkgs.systemd pkgs.diffutils pkgs.gawk];} ''
    failed=0
    ${lib.concatMapStrings compare units}
    [ "$failed" = 0 ]
    # The programs they run, as ones that exist here.
    for name in spoolframe spoolframe-seal; do
      sed -e 's|^ExecStart=/usr/local/bin/spoolframe-server.*|ExecStart=${pkgs.coreutils}/bin/true|' \
          -e 's|/bin/kill|${pkgs.coreutils}/bin/kill|' \
          ${../contrib/systemd}/$name.service > $name.service
    done
    # In user mode, which needs no /run/systemd (the build has none), with
    # systemd's own targets to order against. It exits 0 on an unknown key
    # or a value it cannot parse, only saying so: anything said fails.
    export XDG_RUNTIME_DIR=$TMPDIR/runtime
    mkdir -p "$XDG_RUNTIME_DIR"
    said=$(SYSTEMD_UNIT_PATH=${pkgs.systemd}/example/systemd/user:$PWD: \
      systemd-analyze --user verify --man=no ./spoolframe.service ./spoolframe-seal.service 2>&1)
    if [ -n "$said" ]; then
      echo "$said"
      exit 1
    fi
    touch $out
  ''
