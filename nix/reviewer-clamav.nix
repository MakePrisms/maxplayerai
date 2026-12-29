# Scope the security update to the scanner and its updater. Remove this
# override once the relay's locked nixpkgs includes the patched LTS.
{ clamav, fetchurl, lib }:
if lib.versionAtLeast clamav.version "1.4.7" then clamav else
clamav.overrideAttrs (_: {
  version = "1.4.7";
  src = fetchurl {
    url = "https://github.com/Cisco-Talos/clamav/releases/download/clamav-1.4.7/clamav-1.4.7.tar.gz";
    sha256 = "3f93bf28b193677d09427a19602bf07af30629edbce93fd7f92b92a64e75c027";
  };
})
