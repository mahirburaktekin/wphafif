// procstat <pid>: one line with what a process has used so far:
//   <cpu ns> <phys footprint bytes> <lifetime max phys footprint bytes>
// Phys footprint is the "Memory" column of Activity Monitor. Works for any
// process of the same user, without sudo. Built by measure.sh.
#include <libproc.h>
#include <mach/mach_time.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/resource.h>

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: procstat <pid>\n");
        return 2;
    }
    int pid = atoi(argv[1]);
    struct rusage_info_v4 ri;
    if (proc_pid_rusage(pid, RUSAGE_INFO_V4, (rusage_info_t *)&ri) != 0) {
        perror("proc_pid_rusage");
        return 1;
    }
    // On Apple Silicon these times are in mach ticks, not nanoseconds.
    mach_timebase_info_data_t tb;
    mach_timebase_info(&tb);
    unsigned long long cpu = (ri.ri_user_time + ri.ri_system_time) * tb.numer / tb.denom;
    printf("%llu %llu %llu\n", cpu, ri.ri_phys_footprint, ri.ri_lifetime_max_phys_footprint);
    return 0;
}
