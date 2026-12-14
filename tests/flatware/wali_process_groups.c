#include <stdint.h>

#define WALI(name) __attribute__((import_module("wali"), import_name("SYS_" #name)))
WALI(fork) int64_t fork(void);
WALI(getpid) int64_t getpid(void);
WALI(getppid) int64_t getppid(void);
WALI(getpgrp) int64_t getpgrp(void);
WALI(getpgid) int64_t getpgid(int32_t);
WALI(setpgid) int64_t setpgid(int32_t, int32_t);
WALI(kill) int64_t kill(int32_t, int32_t);
WALI(wait4) int64_t wait4(int32_t, uint32_t *, uint32_t, void *);
WALI(pipe2) int64_t pipe2(int32_t *, uint32_t);
WALI(read) int64_t read(int32_t, void *, uint32_t);
WALI(write) int64_t write(int32_t, const void *, uint32_t);
WALI(close) int64_t close(int32_t);
WALI(dup2) int64_t dup2(int32_t, int32_t);
WALI(execve) int64_t execve(const char *, char **, char **);
__attribute__((import_module("wali"), import_name("__cl_get_argc")))
int32_t argc(void);
__attribute__((import_module("wali"), import_name("__proc_exit"), noreturn))
void exit(int32_t);

enum { EPERM = 1, ESRCH = 3, ECHILD = 10, EACCES = 13, EINVAL = 22 };
enum { SIGKILL = 9 };
enum { READY = 32, GATE = 33 };

static void check(int condition, int status) {
  if (!condition)
    exit(status);
}

static void check_group(int32_t group, int status) {
  check(getpgrp() == group, status);
  check(getpgid(0) == group, status);
  check(getpgid(getpid()) == group, status);
}

static void fork_chain(int depth) {
  int64_t parent = getpid();
  int64_t child = fork();
  check(child >= 0, 140);
  if (!child) {
    check(getppid() == parent, 141);
    if (depth > 1)
      fork_chain(depth - 1);
    exit(depth);
  }
  uint32_t status;
  check(wait4(child, &status, 0, 0) == child, 142);
  check(status == ((uint32_t)depth << 8), 143);
  check(wait4(child, &status, 1, 0) == -ECHILD, 144);
}

static void send(int fd, char byte, int status) {
  check(write(fd, &byte, 1) == 1, status);
}

static void receive(int fd, char expected, int status) {
  char byte;
  check(read(fd, &byte, 1) == 1, status);
  check(byte == expected, status);
}

static int32_t spawn_stage(const int32_t pipes[6], const int32_t start[2],
                           int input, int output, int32_t group, char expected,
                           char sent, int status) {
  int64_t pid = fork();
  check(pid >= 0, 30);
  if (!pid) {
    char unused;
    check(close(start[1]) == 0, 37);
    check(read(start[0], &unused, 1) == 0 && close(start[0]) == 0, 38);
    check_group(group ? group : getpid(), 31);
    for (int i = 0; i < 6; ++i)
      if (pipes[i] != input && pipes[i] != output)
        check(close(pipes[i]) == 0, 32);
    if (input >= 0)
      receive(input, expected, 33);
    send(output, sent, 34);
    exit(status);
  }
  check(setpgid(pid, group) == 0, 35);
  check(getpgid(pid) == (group ? group : pid), 36);
  return pid;
}

static void reap_pipeline(int32_t first, int32_t second, uint32_t first_status,
                          uint32_t second_status) {
  uint32_t status;
  int64_t pid = wait4(-first, &status, 0, 0);
  check(pid == first || pid == second, 40);
  check(status == ((pid == first ? first_status : second_status) << 8), 41);
  int64_t other = wait4(-first, &status, 0, 0);
  check(other == (pid == first ? second : first), 42);
  check(status == ((other == first ? first_status : second_status) << 8), 43);
  check(wait4(-first, &status, 1, 0) == -ECHILD, 44);
}

static void pipelines(void) {
  int32_t pipes[6], start[2];
  for (int i = 0; i < 6; i += 2)
    check(pipe2(&pipes[i], 0) == 0, 50);
  check(pipe2(start, 0) == 0, 57);

  int32_t first = spawn_stage(pipes, start, -1, pipes[1], 0, 0, 'A', 51);
  int32_t second = spawn_stage(pipes, start, pipes[0], pipes[3], first, 'A', 'X', 52);
  int32_t third = spawn_stage(pipes, start, pipes[2], pipes[5], 0, 'X', 'B', 53);
  int32_t fourth = spawn_stage(pipes, start, pipes[4], 1, third, 'B', 'B', 54);
  check(close(start[0]) == 0 && close(start[1]) == 0, 58);
  for (int i = 0; i < 6; ++i)
    check(close(pipes[i]) == 0, 55);

  uint32_t status;
  check(wait4(0, &status, 1, 0) == -ECHILD, 56);
  reap_pipeline(third, fourth, 53, 54);
  reap_pipeline(first, second, 51, 52);
}

static void exec_stage(void) {
  check_group(getpid(), 60);
  send(READY, 'E', 61);
  receive(GATE, 'G', 62);
  exit(63);
}

static void fork_and_exec(int32_t original_group) {
  int32_t ready[2], gate[2];
  check(pipe2(ready, 0) == 0 && pipe2(gate, 0) == 0, 70);
  int64_t child = fork();
  check(child >= 0, 71);
  if (!child) {
    receive(gate[0], 'S', 95);
    int32_t group = getpid();
    check_group(group, 72);
    check(setpgid(0, INT32_MAX) == -EPERM, 73);
    check(setpgid(0, 0) == 0, 74);
    int64_t nested = fork();
    check(nested >= 0, 75);
    if (!nested) {
      check_group(group, 76);
      check(getppid() == group && setpgid(0, 0) == 0, 97);
      int32_t self = getpid();
      check(write(ready[1], &self, sizeof(self)) == sizeof(self), 98);
      receive(gate[0], 'n', 99);
      check(getppid() == group, 112);
      send(ready[1], 'N', 113);
      receive(gate[0], 'g', 114);
      exit(115);
    }
    uint32_t status;
    check(wait4(nested, &status, 0, 0) == nested && status == SIGKILL, 78);
    check(dup2(ready[1], READY) == READY && dup2(gate[0], GATE) == GATE, 79);
    check(close(ready[0]) == 0 && close(ready[1]) == 0 &&
              close(gate[0]) == 0 && close(gate[1]) == 0,
          80);
    char *args[] = {"/bin/groups", "exec", 0}, *env[] = {0};
    execve(args[0], args, env);
    exit(81);
  }
  check(setpgid(child, 0) == 0, 82);
  check(close(ready[1]) == 0 && close(gate[0]) == 0, 83);
  send(gate[1], 'S', 96);
  int32_t nested;
  uint32_t nested_status;
  check(read(ready[0], &nested, sizeof(nested)) == sizeof(nested), 116);
  check(getpgid(nested) == nested, 117);
  check(wait4(nested, &nested_status, 1, 0) == -ECHILD, 118);
  send(gate[1], 'n', 119);
  receive(ready[0], 'N', 113);
  check(kill(-nested, SIGKILL) == 0, 146);
  receive(ready[0], 'E', 84);
  check(getpgid(child) == child, 85);
  check(setpgid(child, original_group) == -EACCES, 86);
  send(gate[1], 'G', 87);
  uint32_t status;
  check(wait4(-child, &status, 0, 0) == child && status == (63u << 8), 88);
  check(close(ready[0]) == 0 && close(gate[1]) == 0, 89);
}

static void group_lifetime(int32_t original_group) {
  int32_t gate[2], children[3];
  check(pipe2(gate, 0) == 0, 100);
  for (int i = 0; i < 3; ++i) {
    int32_t child = fork();
    check(child >= 0, 101);
    if (!child) {
      char unused;
      check(close(gate[1]) == 0, 102);
      check(read(gate[0], &unused, 1) == 0 && close(gate[0]) == 0, 103);
      exit(0);
    }
    children[i] = child;
  }
  int32_t leader = children[0], member = children[1], candidate = children[2];
  check(setpgid(leader, 0) == 0 && setpgid(member, leader) == 0, 104);
  check(setpgid(leader, original_group) == 0, 105);
  check(getpgid(leader) == original_group && getpgid(member) == leader, 106);
  check(setpgid(candidate, leader) == 0 && getpgid(candidate) == leader, 107);
  check(setpgid(member, original_group) == 0 &&
            setpgid(candidate, original_group) == 0,
        108);
  check(setpgid(candidate, leader) == -EPERM &&
            getpgid(candidate) == original_group,
        109);
  check(close(gate[0]) == 0 && close(gate[1]) == 0, 110);
  for (int i = 0; i < 3; ++i) {
    uint32_t status;
    check(wait4(children[i], &status, 0, 0) == children[i] && !status, 111);
  }
}

static void group_signal(void) {
  int32_t ready[2], gate[2], children[3];
  check(pipe2(ready, 0) == 0 && pipe2(gate, 0) == 0, 120);
  for (int i = 0; i < 3; ++i) {
    int32_t child = fork();
    check(child >= 0, 121);
    if (!child) {
      check(close(ready[0]) == 0 && close(gate[1]) == 0, 122);
      send(ready[1], 'R', 123);
      check(close(ready[1]) == 0, 124);
      receive(gate[0], 'G', 125);
      exit(7);
    }
    children[i] = child;
  }
  int32_t leader = children[0], member = children[1], other = children[2];
  check(setpgid(leader, 0) == 0 && setpgid(member, leader) == 0, 126);
  check(kill(leader, 0) == 0 && kill(-leader, 0) == 0, 127);
  check(kill(0, 0) == 0 && kill(-1, 0) == 0, 128);
  check(close(ready[1]) == 0 && close(gate[0]) == 0, 129);
  for (int i = 0; i < 3; ++i)
    receive(ready[0], 'R', 130);
  check(kill(-leader, SIGKILL) == 0, 131);
  uint32_t status;
  int64_t reaped = wait4(-leader, &status, 0, 0);
  check((reaped == leader || reaped == member) && status == SIGKILL, 132);
  check(wait4(-leader, &status, 0, 0) == (reaped == leader ? member : leader) &&
            status == SIGKILL,
        133);
  check(kill(leader, 0) == -ESRCH && kill(-leader, 0) == -ESRCH, 134);
  check(wait4(other, &status, 1, 0) == 0, 135);
  send(gate[1], 'G', 136);
  check(close(gate[1]) == 0 && close(ready[0]) == 0, 137);
  check(wait4(other, &status, 0, 0) == other && status == (7u << 8), 138);
}

void _start(void) {
  if (argc() > 1)
    exec_stage();
  int64_t group = getpgrp();
  check(group > 0, 90);
  check_group(group, 91);
  check(getpgid(INT32_MAX) == -ESRCH, 92);
  check(setpgid(INT32_MAX, 0) == -ESRCH, 93);
  check(setpgid(0, -1) == -EINVAL, 94);
  fork_chain(3);
  pipelines();
  fork_and_exec(group);
  group_lifetime(group);
  group_signal();
  exit(0);
}
