# BIOS boot fixture. Send a readiness marker over COM1, then report the
# next two characters translated by the guest BIOS keyboard handler.
.code16
.global _start
.text
_start:
    cli
    xorw %ax, %ax
    movw %ax, %ds
    movw %ax, %ss
    movw $0x7c00, %sp
    cld
    sti

    movw $0x3fb, %dx
    movb $0x80, %al
    outb %al, %dx
    movw $0x3f8, %dx
    movb $1, %al
    outb %al, %dx
    incw %dx
    xorb %al, %al
    outb %al, %dx
    movw $0x3fb, %dx
    movb $3, %al
    outb %al, %dx

    movw $ready, %si
next:
    lodsb
    testb %al, %al
    jz keyboard
    call serial
    jmp next

keyboard:
    movw $2, %cx
read_key:
    movb $0, %ah
    int $0x16
    call serial
    loop read_key
    movb $10, %al
    call serial
halt:
    hlt
    jmp halt

serial:
    pushw %ax
    movw $0x3fd, %dx
serial_wait:
    inb %dx, %al
    testb $0x20, %al
    jz serial_wait
    popw %ax
    movw $0x3f8, %dx
    outb %al, %dx
    ret

ready:
    .asciz "READY\n"
.org 510
.word 0xaa55
