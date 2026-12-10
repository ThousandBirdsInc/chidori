# Chidori agent service for Floo.
#
# The container recipe from docs/deployment.md, unchanged except for the
# comments: Floo builds this Dockerfile and runs it as one long-lived,
# always-on service instance (no replicas, no scale-to-zero; see README.md).
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && curl -fsSL https://raw.githubusercontent.com/ThousandBirdsInc/chidori/main/scripts/install.sh | sh \
    && mv /root/.chidori/bin/chidori /usr/local/bin/ \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY . .
EXPOSE 8080
# --host 0.0.0.0 makes the port reachable from outside the container; the
# server then requires CHIDORI_API_KEY at startup (set it as a Floo secret).
CMD ["chidori", "serve", "agent.ts", "--host", "0.0.0.0", "--port", "8080"]
