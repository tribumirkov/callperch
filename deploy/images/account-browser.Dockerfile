FROM account-base
COPY --from=service-runtime /usr/local/bin/callperch /usr/local/bin/callperch
COPY --from=service-runtime /usr/share/callperch/sqlite-version /usr/share/callperch/sqlite-version
COPY --from=account-files --chmod=0555 entrypoint /usr/local/bin/callperch-account-browser
ENTRYPOINT ["/usr/local/bin/callperch-account-browser"]
