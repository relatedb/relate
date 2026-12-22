### Notes

- CI: the Sonic stage image is restored from the Actions cache (keyed on its Dockerfile and scripts, saved from `main`) instead of rebuilt in every job, and the Sonic lanes skip the host mold install their container never uses. No product change.
