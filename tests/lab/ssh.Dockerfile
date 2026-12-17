# An SSH server whose user may only use SFTP, as many backup hosts are.
FROM alpine:3
RUN apk add --no-cache openssh-server openssh-sftp-server curl age zstd \
    && ssh-keygen -A \
    && adduser -D store && passwd -u store \
    && install -d -o store -g store -m 700 /home/store/.ssh /home/store/backups \
    && printf 'PasswordAuthentication no\nPermitRootLogin no\nSubsystem sftp internal-sftp\nForceCommand internal-sftp\n' > /etc/ssh/sshd_config
CMD ["/usr/sbin/sshd", "-D", "-e"]
