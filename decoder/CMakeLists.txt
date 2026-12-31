cmake_minimum_required(VERSION 3.20)
project(ws_decoder LANGUAGES C CXX Fortran)

# Builds two command-line programs from unmodified WSJT-X sources:
#   ws-decoder  FT8/FT4 decoder and message encoder (see helper/README.md)
#   wsprd       WSPR decoder, exactly as WSJT-X ships it

if(NOT CMAKE_BUILD_TYPE)
  set(CMAKE_BUILD_TYPE Release)
endif()
set(CMAKE_CXX_STANDARD 14)
set(CMAKE_Fortran_MODULE_DIRECTORY ${CMAKE_BINARY_DIR}/modules)

find_path(FFTW3F_INCLUDE fftw3.h REQUIRED)
find_library(FFTW3F_LIB fftw3f REQUIRED)
find_library(FFTW3F_THREADS_LIB fftw3f_threads REQUIRED)
find_path(BOOST_CRC_INCLUDE boost/crc.hpp REQUIRED)   # header only

include(sources.cmake)
set(WSJTX ${CMAKE_CURRENT_SOURCE_DIR}/wsjtx)
list(TRANSFORM WSJTX_SOURCES PREPEND ${WSJTX}/)

# Same Fortran options WSJT-X uses, so results match. Bounds checks stay on:
# a bad index stops the helper, which the app restarts, instead of corrupting it.
set(FORTRAN_OPTS -O3 -fbounds-check -funroll-all-loops -fno-f2c
    -ffpe-summary=none -fno-second-underscore -w)

add_executable(ws-decoder
  helper/main.c
  helper/bridge.f90
  ${WSJTX_SOURCES})
target_include_directories(ws-decoder PRIVATE
  ${WSJTX} ${WSJTX}/lib ${FFTW3F_INCLUDE} ${BOOST_CRC_INCLUDE})
target_compile_definitions(ws-decoder PRIVATE BIGSYM=1)
target_compile_options(ws-decoder PRIVATE
  $<$<COMPILE_LANGUAGE:Fortran>:${FORTRAN_OPTS};-fopenmp>
  $<$<COMPILE_LANGUAGE:C>:-O3;-w>)
target_link_libraries(ws-decoder PRIVATE ${FFTW3F_THREADS_LIB} ${FFTW3F_LIB} gomp)
target_link_directories(ws-decoder PRIVATE ${CMAKE_Fortran_IMPLICIT_LINK_DIRECTORIES})

add_executable(wsprd
  ${WSJTX}/lib/wsprd/wsprd.c
  ${WSJTX}/lib/wsprd/wsprsim_utils.c
  ${WSJTX}/lib/wsprd/wsprd_utils.c
  ${WSJTX}/lib/wsprd/fano.c
  ${WSJTX}/lib/wsprd/jelinek.c
  ${WSJTX}/lib/wsprd/tab.c
  ${WSJTX}/lib/wsprd/nhash.c
  ${WSJTX}/lib/init_random_seed.c
  ${WSJTX}/lib/indexx.f90
  ${WSJTX}/lib/wsprd/osdwspr.f90)
target_include_directories(wsprd PRIVATE ${WSJTX}/lib ${FFTW3F_INCLUDE})
target_compile_options(wsprd PRIVATE
  $<$<COMPILE_LANGUAGE:Fortran>:${FORTRAN_OPTS}>
  $<$<COMPILE_LANGUAGE:C>:-O3;-w>)
target_link_libraries(wsprd PRIVATE ${FFTW3F_LIB})
