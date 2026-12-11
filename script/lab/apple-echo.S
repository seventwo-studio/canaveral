// Linux ARM64, no runtime dependencies. Echo the host's probe on vsock 1024.
.text
.global _start
_start:
    sub sp, sp, #128
    mov x0, #40
    mov x1, #1
    mov x2, #0
    mov x8, #198
    svc #0
    tbnz x0, #63, fail
    mov x19, x0
    adr x1, address
    mov x2, #16
    mov x8, #200
    svc #0
    tbnz x0, #63, fail
    mov x0, x19
    mov x1, #1
    mov x8, #201
    svc #0
    tbnz x0, #63, fail
    mov x0, #1
    adr x1, listening
    mov x2, #(listening_end - listening)
    mov x8, #64
    svc #0
accept:
    mov x0, x19
    mov x1, #0
    mov x2, #0
    mov x8, #202
    svc #0
    tbnz x0, #63, fail
    mov x20, x0
    mov x23, #0
read:
    mov x0, x20
    mov x1, sp
    mov x2, #128
    mov x8, #63
    svc #0
    cmp x0, #0
    b.le drain
    ldrb w9, [sp]
    cmp w9, #'H'
    cset w9, eq
    orr x23, x23, x9
    mov x21, x0
    mov x22, sp
write:
    mov x0, x20
    mov x1, x22
    mov x2, x21
    mov x8, #64
    svc #0
    cmp x0, #0
    b.le close
    add x22, x22, x0
    subs x21, x21, x0
    b.ne write
    b read
drain:
    cbz x23, close
    // Keep the guest write half open while the helper fences the VM.
    adr x0, hold_time
    mov x1, #0
    mov x8, #101
    svc #0
close:
    mov x0, x20
    mov x8, #57
    svc #0
    b accept
fail:
    mov x0, #2
    adr x1, failed
    mov x2, #(failed_end - failed)
    mov x8, #64
    svc #0
    mov x0, #1
    mov x8, #93
    svc #0
.p2align 2
address:
    .short 40, 0
    .long 1024, 0xffffffff, 0
.p2align 3
hold_time:
    .quad 60, 0
listening:
    .ascii "Canaveral lab: guest vsock listening on 1024\n"
listening_end:
failed:
    .ascii "Canaveral lab: guest vsock setup or accept failed\n"
failed_end:
