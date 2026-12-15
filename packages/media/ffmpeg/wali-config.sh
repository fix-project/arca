# Results of FFmpeg's configure checks against the packaged WALI libc and libm.
wali_libc() {
    enable access clock_gettime fcntl fork getauxval getenv getopt getrusage gettimeofday \
        glob glob_h isatty lstat memalign mkstemp mmap mprotect nanosleep posix_memalign \
        sched_getaffinity setrlimit stdlib_h strerror_r struct_stat_st_mtim_tv_nsec \
        sys_auxv_h sys_stat_h sysconf time_h usleep
}

wali_headers() {
    enable dirent_h malloc_h poll_h sys_param_h sys_resource_h sys_select_h sys_time_h \
        sys_un_h termios_h unistd_h
}

wali_math() {
    enable $MATH_FUNCS $COMPLEX_FUNCS
}
