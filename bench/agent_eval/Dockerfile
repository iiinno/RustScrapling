FROM archlinux:latest

ENV PYTHONUNBUFFERED=1 \
    PIP_NO_CACHE_DIR=1 \
    OPENAI_API_BASE=http://127.0.0.1:3425/v1 \
    AGENT_EVAL_MODEL=openai/auto/deepseek-v4.1-flash-1017 \
    MSWEA_COST_TRACKING=ignore_errors

# Match host Arch Linux shared libraries (glibc, libxml2, icu) so host-built
# rustscrapling / rscr binaries run natively inside the sandbox.
RUN pacman -Syu --noconfirm --needed \
    bash \
    ca-certificates \
    coreutils \
    curl \
    git \
    icu \
    jq \
    libxml2 \
    procps-ng \
    python \
    python-pip \
    ripgrep \
    util-linux \
    && pacman -Scc --noconfirm

# Install mini-swe-agent (v2+ with LiteLLM) and pytest for in-container self-checks
RUN pip install --break-system-packages --ignore-installed "mini-swe-agent>=2.0.0" pytest

# Create an unprivileged agent user and lock down /opt/agent_eval (root:root 700)
# so the evaluated agent cannot read fixtures_server.py or tasks.toml directly.
RUN useradd -m -s /bin/bash agent \
    && mkdir -p /opt/agent_eval /workspace /runs \
    && chown agent:agent /workspace \
    && chmod 755 /workspace \
    && chmod 777 /runs

WORKDIR /opt/agent_eval
COPY . /opt/agent_eval/
RUN chown -R root:root /opt/agent_eval && chmod -R 700 /opt/agent_eval

WORKDIR /workspace
ENTRYPOINT ["python3", "/opt/agent_eval/runner.py"]
