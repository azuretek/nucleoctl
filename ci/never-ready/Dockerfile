# A release that listens, passes its Docker health check and answers requests, and never finishes starting: its
# /readyz always answers 503. CI updates to it to prove update rolls back by itself when a release is not ready.
ARG BASE
FROM ${BASE}
COPY never-ready.cjs /opt/never-ready.cjs
ENV NODE_OPTIONS=--require=/opt/never-ready.cjs
