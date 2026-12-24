#pragma once

#include <stdbool.h>

#include <cpu/isr.h>

extern void TASK_create_idle_process();
extern void TASK_init_idle_thread();
extern void TASK_init_scheduler();
extern void TASK_create_init_process();
extern void TASK_before_usermode(TrapFrame* frame, bool from_syscall);