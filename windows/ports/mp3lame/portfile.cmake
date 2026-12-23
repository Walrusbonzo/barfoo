# LAME 4.1, which FFmpeg's libmp3lame encoder uses. It stands in for vcpkg's own port, which is
# still at 3.100 and patches project files that LAME 4 no longer has. setup-deps.ps1 copies it
# beside the changed ffmpeg port.
#
# Built with LAME's own Visual Studio project for a static library without its MP3 decoder, so
# it needs no mpg123. It ends up inside avcodec's DLL, as on Android.

vcpkg_check_linkage(ONLY_STATIC_LIBRARY)

vcpkg_from_sourceforge(
    OUT_SOURCE_PATH SOURCE_PATH
    REPO lame/lame
    REF ${VERSION}
    FILENAME "lame-${VERSION}.tar.gz"
    SHA512 3dec4bff466acb4211eb4e4926cd8845c247438b80cb1e51f87f320bf9fab44c7a2b541744e3c1b7166c826359e95ce61e16298be03ec4de9dbbf379e10f2601
)

# The project is built by itself, not from a solution (LAME's .slnx files need a recent Visual
# Studio), so the output folders are placed from the project's folder, which is the same one.
vcpkg_replace_string("${SOURCE_PATH}/vc_solution/vs_lame_config.props"
    [[$(SolutionDir)..]]
    [[$(MSBuildProjectDirectory)\..]]
)

vcpkg_msbuild_install(
    SOURCE_PATH "${SOURCE_PATH}"
    PROJECT_SUBPATH "vc_solution/vs_libmp3lame_nodec.vcxproj"
    PLATFORM x64
)

# The name vcpkg's ffmpeg port looks for.
file(RENAME "${CURRENT_PACKAGES_DIR}/lib/libmp3lame-static-nodec.lib" "${CURRENT_PACKAGES_DIR}/lib/libmp3lame.lib")
if(EXISTS "${CURRENT_PACKAGES_DIR}/debug/lib/libmp3lame-static-nodec.lib")
    file(RENAME "${CURRENT_PACKAGES_DIR}/debug/lib/libmp3lame-static-nodec.lib" "${CURRENT_PACKAGES_DIR}/debug/lib/libmp3lame.lib")
endif()

file(COPY "${SOURCE_PATH}/include/lame.h" DESTINATION "${CURRENT_PACKAGES_DIR}/include/lame")
vcpkg_install_copyright(FILE_LIST "${SOURCE_PATH}/COPYING")
