CC = ../../build/musl/bin/musl-gcc
CCFLAGS = -m32 -mtune=generic -c -Wno-discarded-qualifiers -fms-extensions -Wno-shift-count-overflow -O2 -g -ffunction-sections -fdata-sections
LD = ../../build/musl/bin/musl-gcc
LD_FLAGS = -z max-page-size=0x1000 -Wl,--gc-sections
AS = nasm
ASFlAGS = -felf32

SOURCE_FILES := $(shell find . -name "*.c" -or -name *.asm -or -name *.s)
OBJS := $(SOURCE_FILES:%=$(BUILD_FOLDER)/%.o)

PROGRAM_NAMES := $(filter-out build,$(shell ls -d */ | sed "s/\/$$//"))
PROGRAMS := $(PROGRAM_NAMES:%=../../initrd/bin/%)

default: all

all: $(PROGRAMS)

clean:
	@rm -rf build

.SUFFIXES:

define MAKE_PROGRAM

build/$(1)/$(1): $(2) ../../build/musl/lib/libc.a
	@echo "linking $(1) from $(2)"
	@mkdir -p $$(dir $$@)
	@$(LD) $(LD_FLAGS) -o $$@ $(2)

../../initrd/bin/$(1): build/$(1)/$(1)
	@echo "copying stripped $(1) to initrd"
	@mkdir -p $$(dir $$@)
	@cp $$< $$@
	@strip --strip-all $$@

build/$(1)/%.c.o: $(1)/%.c
	@echo "compiling '$$<' to '$$@' for $(1)"
	@mkdir -p $$(dir $$@)
	@$(CC) $(CCFLAGS) $$< -o $$@ -I $(1)/include

endef

$(foreach NAME, $(PROGRAM_NAMES), $(eval $(call MAKE_PROGRAM,$(NAME),$(shell find $(NAME) -name "*.c" | sed "s|$$|.o|" | sed "s|^|build/|"))))

