#pragma once

#define SYSCALL_INT 0x80

void SYSCALL_init_bootstrap();
void SYSCALL_init_core();