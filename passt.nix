{ passt }:
passt.overrideAttrs (prev: {
  patches = (prev.patches or [ ]) ++ [ ./patches/passt-spawn-before-dropping-caps.patch ];
})
