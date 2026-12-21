# disc-ripper: image DVDs and Blu-rays, identify them with an agent, rip with MakeMKV, file into a library.
#
# Building this image builds MakeMKV from its published source and so accepts the MakeMKV licence
# (https://www.makemkv.com/eula/): pass --build-arg MAKEMKV_ACCEPT_EULA=yes to say you do. MakeMKV needs a
# key (the free beta key or a purchased one) in /config/home/.MakeMKV/settings.conf at run time; see README.
ARG DEBIAN=trixie-slim

# disc-ripper itself. Same Debian release as the runtime, so the glibc matches.
FROM rust:1-trixie AS rust
WORKDIR /src
# Dependencies first, from the manifest and lock file only, so a source change does not rebuild them.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked && rm -rf src
COPY src src
COPY prompts prompts
COPY config.example.toml ./
RUN touch src/main.rs && cargo build --release --locked && strip target/release/disc-ripper

# MakeMKV and libdvdcss, from their published sources.
FROM debian:${DEBIAN} AS makemkv
ARG MAKEMKV_VERSION=2.1.0
ARG MAKEMKV_OSS_VERSION=2.1.1
ARG MAKEMKV_ACCEPT_EULA=no
ARG LIBDVDCSS_VERSION=1.4.3
RUN test "$MAKEMKV_ACCEPT_EULA" = yes || { echo "Pass --build-arg MAKEMKV_ACCEPT_EULA=yes to accept the MakeMKV licence"; exit 1; }
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential pkg-config curl ca-certificates bzip2 libssl-dev libexpat1-dev zlib1g-dev \
      libavcodec-dev libavutil-dev \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
RUN OSS=${MAKEMKV_OSS_VERSION:-$MAKEMKV_VERSION} \
 && curl -fsSLO https://download.makemkv.com/download/makemkv-oss-$OSS.tar.gz \
 && curl -fsSLO https://download.makemkv.com/download/makemkv-bin-$MAKEMKV_VERSION.tar.gz \
 && curl -fsSLO https://download.videolan.org/pub/libdvdcss/$LIBDVDCSS_VERSION/libdvdcss-$LIBDVDCSS_VERSION.tar.bz2 \
 && tar xzf makemkv-oss-$OSS.tar.gz && tar xzf makemkv-bin-$MAKEMKV_VERSION.tar.gz && tar xjf libdvdcss-$LIBDVDCSS_VERSION.tar.bz2 \
 && cd /src/makemkv-oss-$OSS && ./configure --disable-gui --prefix=/usr/local && make -j"$(nproc)" && make install \
 && cd /src/makemkv-bin-$MAKEMKV_VERSION && mkdir -p tmp && echo accepted > tmp/eula_accepted && make install PREFIX=/usr/local \
 && cd /src/libdvdcss-$LIBDVDCSS_VERSION && ./configure --prefix=/usr/local && make -j"$(nproc)" && make install

# OCR runtime: ONNX Runtime (CPU) and RapidOCR's three PaddleOCR models, pinned by SHA-256. They land at the
# settings' defaults (paths.onnxruntime, paths.ocr_models), so reading text needs no environment variables
# and no network.
FROM debian:${DEBIAN} AS ocr
ARG ORT_VERSION=1.32.0
ARG ORT_SHA256=bb169b7e374731730d2ae406fb39de7be4b315f413a9132efe896261c31bb503
ARG RAPIDOCR_MODELS=https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.10.0/onnx
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates && rm -rf /var/lib/apt/lists/*
RUN mkdir -p /out/lib \
 && curl -fsSL -o /tmp/ort.tgz https://github.com/microsoft/onnxruntime/releases/download/v${ORT_VERSION}/onnxruntime-linux-x64-${ORT_VERSION}.tgz \
 && echo "$ORT_SHA256  /tmp/ort.tgz" | sha256sum -c \
 && tar xzf /tmp/ort.tgz --no-same-owner -C /out/lib --strip-components=2 onnxruntime-linux-x64-${ORT_VERSION}/lib/libonnxruntime.so.${ORT_VERSION} \
 && ln -s libonnxruntime.so.${ORT_VERSION} /out/lib/libonnxruntime.so && rm /tmp/ort.tgz
RUN mkdir -p /out/share/rapidocr && cd /out/share/rapidocr \
 && curl -fsSLO $RAPIDOCR_MODELS/PP-OCRv6/det/PP-OCRv6_det_small.onnx \
 && curl -fsSLO $RAPIDOCR_MODELS/PP-OCRv6/rec/PP-OCRv6_rec_small.onnx \
 && curl -fsSLO $RAPIDOCR_MODELS/PP-OCRv4/cls/ch_ppocr_mobile_v2.0_cls_mobile.onnx \
 && printf '%s  %s\n' \
      090f04abcd9d9a7498bc4ebf677e4cb9bdce1fe4197ddb7e529f1ef44e1ff94f PP-OCRv6_det_small.onnx \
      6f327246b50388f3c176ae304bd95767ea6dc0c9ae92153ef8cbe210b3c14884 PP-OCRv6_rec_small.onnx \
      e47acedf663230f8863ff1ab0e64dd2d82b838fceb5957146dab185a89d6215c ch_ppocr_mobile_v2.0_cls_mobile.onnx \
    | sha256sum -c

# Speech-to-text for the agents' `speech` tool: whisper.cpp (MIT) built for any x86-64 CPU, and OpenAI's
# multilingual Whisper base model (MIT) in ggml form, pinned by SHA-256. They land at the settings' defaults
# (paths.whisper_cli on PATH, paths.whisper_model). WHISPER_CPP_VERSION= (empty) leaves both out; the tool is
# then not offered.
FROM debian:${DEBIAN} AS whisper
ARG WHISPER_CPP_VERSION=1.8.2
ARG WHISPER_MODEL_SHA256=60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe
RUN mkdir -p /out/bin /out/share/whisper && if [ -n "$WHISPER_CPP_VERSION" ]; then \
      apt-get update && apt-get install -y --no-install-recommends build-essential cmake curl ca-certificates \
      && curl -fsSL https://github.com/ggml-org/whisper.cpp/archive/refs/tags/v$WHISPER_CPP_VERSION.tar.gz | tar xz -C /tmp \
      && cmake -S /tmp/whisper.cpp-$WHISPER_CPP_VERSION -B /tmp/wb -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF \
           -DGGML_NATIVE=OFF -DGGML_OPENMP=OFF -DWHISPER_BUILD_TESTS=OFF -DWHISPER_SDL2=OFF \
      && cmake --build /tmp/wb -j"$(nproc)" --target whisper-cli \
      && install -s /tmp/wb/bin/whisper-cli /out/bin/whisper-cli \
      && curl -fsSL -o /out/share/whisper/ggml-base.bin https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin \
      && echo "$WHISPER_MODEL_SHA256  /out/share/whisper/ggml-base.bin" | sha256sum -c; fi

FROM debian:${DEBIAN}
ARG CLAUDE_AGENT_ACP_VERSION=0.118.1
# Where the source is published (the repository has no public home yet): --build-arg SOURCE_URL=https://...
ARG SOURCE_URL=
LABEL org.opencontainers.image.title="disc-ripper" \
      org.opencontainers.image.description="Image DVDs and Blu-rays, identify them with an AI agent, rip with MakeMKV, file into a Jellyfin or Plex library" \
      org.opencontainers.image.source="${SOURCE_URL}" \
      org.opencontainers.image.licenses="Apache-2.0"
# What the binary runs: ddrescue (capture), lsdvd and blkid (disc details), ffmpeg/ffprobe (frames, probing,
# remuxing), 7z (DVD file sizes for TheDiscDB), git (TheDiscDB's catalogue), libudfread (Blu-ray UDF, dlopened).
# libssl, libexpat, zlib and ffmpeg's libraries are MakeMKV's; ca-certificates for TMDb, TheDiscDB and agents;
# tzdata so TZ sets the local time of run folder names and logs. tini is the container's PID 1 (below).
# rsync, openssh-client and rclone are for command hooks (docs/hooks.md, examples/hooks/).
RUN apt-get update && apt-get install -y --no-install-recommends \
      gddrescue lsdvd ffmpeg 7zip git ca-certificates libudfread0 tzdata tini rsync openssh-client rclone \
      libssl3t64 libexpat1 zlib1g \
 && rm -rf /var/lib/apt/lists/*
COPY --from=makemkv /usr/local /usr/local
COPY --from=ocr /out /usr/local
COPY --from=whisper /out /usr/local
COPY --from=rust /src/target/release/disc-ripper /usr/local/bin/disc-ripper
COPY config.example.toml /usr/local/share/doc/disc-ripper/config.example.toml
RUN ldconfig
# Agents. Each is signed in by its user through its own vendor's login; nothing here holds a credential.
RUN if [ -n "$CLAUDE_AGENT_ACP_VERSION" ]; then \
      apt-get update && apt-get install -y --no-install-recommends curl \
      && mkdir -p /opt/agents/claude && cd /opt/agents/claude \
      && curl -fsSL https://github.com/agentclientprotocol/claude-agent-acp/releases/download/v$CLAUDE_AGENT_ACP_VERSION/claude-agent-acp-linux-x64.tar.gz | tar xz \
      && ln -s /opt/agents/claude/claude-agent-acp /usr/local/bin/claude-agent-acp \
      && ln -s /opt/agents/claude/claude /usr/local/bin/claude \
      && apt-get purge -y --auto-remove curl && rm -rf /var/lib/apt/lists/*; fi
# The prompts are built into the binary (paths.prompts = "" uses them); a folder of <role>.md overrides them.
ENV DISC_RIPPER_CONFIG=/config/disc-ripper.toml HOME=/config/home
RUN useradd -u 1000 -G cdrom -m -d /config/home ripper
WORKDIR /config/home
USER ripper
# No HEALTHCHECK: `watch` is the container's main process, so the container stops when it does, and there is
# no cheaper honest probe of a drive or an agent yet.
# tini runs as PID 1 and starts disc-ripper as its child. An agent leaves processes behind when it exits (the
# claude-agent-acp adapter's `claude` children); the kernel hands those orphans to PID 1, which must reap them
# or they stay as zombies, one or more per agent run. tini reaps them and passes signals (docker stop's
# SIGTERM) on to disc-ripper. No `init: true` / `docker run --init` is needed with this image.
ENTRYPOINT ["/usr/bin/tini", "--", "disc-ripper"]
CMD ["watch"]
