# cmake-rs leaves the choice of compiler to the toolchain file.
set(CMAKE_C_COMPILER "$ENV{CC_x86_64_unknown_linux_musl}")

if(CMAKE_PROJECT_NAME STREQUAL "HDF5")
    include_guard(GLOBAL)
    # Omit the build directory from the default plugin search path.
    set(H5_DEFAULT_PLUGINDIR "/usr/local/hdf5/lib/plugin")
    # HDF5 2.3 generates the build summary even with embedded libinfo off.
    # Use its empty version so the installation path and flags stay private.
    cmake_language(DEFER CALL configure_file
        "${HDF5_SOURCE_DIR}/src/H5build_settings.off.c.in"
        "${HDF5_BINARY_DIR}/src/H5build_settings.c" COPYONLY)
endif()
