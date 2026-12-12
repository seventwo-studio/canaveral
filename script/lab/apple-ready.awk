/EXT4-fs \(vda1\): mounted filesystem/ { mounted = 1 }
mounted && (/systemd\[1\]: systemd .* running in system mode/ || /CANAVERAL_LAB_GUEST_READY/) {
    ready = 1
}
END { exit !ready }
