FROM python:3.12-slim-bookworm

ENV DEBIAN_FRONTEND=noninteractive \
    PYTHONUNBUFFERED=1 \
    PIP_NO_CACHE_DIR=1 \
    OPENAI_API_BASE=http://127.0.0.1:3425/v1 \
    OPENAI_API_KEY=magpie-local \
    AGENT_EVAL_MODEL=openai/auto/deepseek-v4.1-flash-1017 \
    MSWEA_COST_TRACKING=ignore_errors

RUN apt-get update && apt-get install -y --no-install-recommends \
    bash \
    ca-certificates \
    coreutils \
    curl \
    git \
    jq \
    procps \
    ripgrep \
    && rm -rf /var/lib/apt/lists/*

# Install mini-swe-agent (v2+ with LiteLLM) and pytest for in-container self-checks
RUN pip install --upgrade pip && \
    pip install "mini-swe-agent>=2.0.0" pytest

WORKDIR /opt/agent_eval
COPY . /opt/agent_eval/

# Isolated working directory for agent commands
RUN mkdir -p /workspace /runs && chmod 777 /workspace /runs

WORKDIR /workspace
ENTRYPOINT ["python3", "/opt/agent_eval/runner.py"]
