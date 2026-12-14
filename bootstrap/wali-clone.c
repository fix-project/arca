#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <unistd.h>

__asm__(".globaltype __stack_pointer, i32");

__attribute__((import_module("flatware_vfork"), import_name("run"))) int
run_vfork(int (*entry)(void *), void *argument);

__attribute__((visibility("hidden"))) int
__clone(int (*entry)(void *), void *stack, int flags, void *argument, ...) {
  (void)stack;
  if (flags == (CLONE_VM | CLONE_VFORK | SIGCHLD)) {
    unsigned stack_pointer;
    __asm__ volatile("global.get __stack_pointer\n\tlocal.set %0"
                     : "=r"(stack_pointer));
    int result = run_vfork(entry, argument);
    __asm__ volatile("local.get %0\n\tglobal.set __stack_pointer"
                     : : "r"(stack_pointer) : "memory");
    return result;
  }
  if (flags != SIGCHLD)
    return -ENOSYS;

  pid_t pid = fork();
  if (!pid)
    _exit(entry(argument));
  return pid < 0 ? -errno : pid;
}
