# Staged OSS-Fuzz builder image for omnizip.
#
# Target location in google/oss-fuzz: projects/omnizip/Dockerfile
# Status: staged in this repository; not yet submitted. See oss-fuzz/README.md.

FROM gcr.io/oss-fuzz-base/base-builder-rust:ubuntu-24-04

RUN git clone --depth 1 https://github.com/omnizip/omnizip-rs.git omnizip-rs

WORKDIR $SRC/omnizip-rs

COPY build.sh $SRC/
