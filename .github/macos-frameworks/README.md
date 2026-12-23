# Apple frameworks for the linker

The release workflow builds the macOS programs on Linux, where Apple's frameworks do not exist. These
files tell the linker which functions of them the program uses; macOS provides the functions
themselves. Nothing here comes from Apple's SDK.

If a dependency starts to use another function, the build stops with an undefined symbol. Add its
name, with the leading `_`, to the file of its framework.
