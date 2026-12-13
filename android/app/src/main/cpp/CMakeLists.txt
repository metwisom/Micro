cmake_minimum_required(VERSION 3.22)
project(opusjni C)

include(FetchContent)

# Build a static libopus (no shared lib / tests / programs) for the NDK target.
set(OPUS_BUILD_SHARED_LIBRARY OFF CACHE BOOL "" FORCE)
set(OPUS_BUILD_PROGRAMS OFF CACHE BOOL "" FORCE)
set(OPUS_BUILD_TESTING OFF CACHE BOOL "" FORCE)
set(BUILD_TESTING OFF CACHE BOOL "" FORCE)

# Use a pre-fetched source archive for offline builds. Always enforce the same hash.
if(DEFINED ENV{MICRO_OPUS_ARCHIVE} AND NOT "$ENV{MICRO_OPUS_ARCHIVE}" STREQUAL "")
    file(TO_CMAKE_PATH "$ENV{MICRO_OPUS_ARCHIVE}" OPUS_URLS)
else()
    set(OPUS_URLS
        https://downloads.xiph.org/releases/opus/opus-1.6.1.tar.gz
        https://github.com/xiph/opus/releases/download/v1.6.1/opus-1.6.1.tar.gz)
endif()
FetchContent_Declare(
    opus
    URL ${OPUS_URLS}
    TIMEOUT 120
    INACTIVITY_TIMEOUT 30
    # Pin the tarball so a compromised mirror / MITM of the download can't slip tampered libopus
    # into the APK. Update this hash whenever the Opus version above changes.
    URL_HASH SHA256=6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1
)
FetchContent_MakeAvailable(opus)

add_library(opusjni SHARED opus_jni.c)
target_link_libraries(opusjni opus log)

# Opus hardening uses __FILE__. Keep diagnostics useful without embedding
# developer home directories or making release libraries depend on checkout paths.
if(CMAKE_C_COMPILER_ID MATCHES "Clang")
    # The NDK hashes the unstripped output for the ELF build ID. Map the
    # include paths too, as the JNI wrapper includes headers from Opus.
    foreach(native_target IN ITEMS opus opusjni)
        target_compile_options(${native_target} PRIVATE
            "-ffile-prefix-map=${opus_SOURCE_DIR}=opus"
            "-ffile-prefix-map=${CMAKE_CURRENT_SOURCE_DIR}=jni"
            "-fdebug-compilation-dir=.")
        if(CMAKE_ANDROID_NDK)
            target_compile_options(${native_target} PRIVATE "-fdebug-prefix-map=${CMAKE_ANDROID_NDK}=ndk")
        endif()
    endforeach()
endif()
