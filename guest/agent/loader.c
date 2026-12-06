// FerryProbe.app's executable: a stable, signed shell that keeps the Screen Recording permission
// macOS grants it (TCC keys an ad-hoc signed app by its code hash, so it must not change), and runs
// the capture code from a dylib that can be rebuilt freely.
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>

int main(int argc, char **argv) {
    char path[1024];
    snprintf(path, sizeof path, "%s/CoreFerry/agent/libferry.dylib", getenv("HOME"));
    void *lib = dlopen(path, RTLD_NOW);
    if (!lib) { fprintf(stderr, "loader: %s\n", dlerror()); return 1; }
    int (*entry)(int, char **) = (int (*)(int, char **))dlsym(lib, "ferry_main");
    if (!entry) { fprintf(stderr, "loader: no ferry_main in %s\n", path); return 1; }
    return entry(argc, argv);
}
